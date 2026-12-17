/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Isolated per-session process lifecycle:
//! `Xvfb` + private `pulseaudio` (null sink) + `facet-client` + `selkies`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use facet_proto::Link;
use serde::{Deserialize, Serialize};

const MIN_DISPLAY: u32 = 100;
const MAX_DISPLAY: u32 = 199;
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
const MIN_WIDTH: u32 = 400;
const MIN_HEIGHT: u32 = 300;
const MAX_WIDTH: u32 = 3840;
const MAX_HEIGHT: u32 = 2160;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub facet_client_bin: String,
    pub selkies_bin: String,
    pub selkies_web_root: Option<String>,
    pub xvfb_bin: String,
    pub pulseaudio_bin: String,
    pub runtime_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub max_sessions: usize,
    pub default_idle_timeout_sec: u64,
}

impl BridgeConfig {
    pub fn from_env() -> Self {
        let env_or = |key: &str, default: &str| {
            std::env::var(key)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        Self {
            facet_client_bin: env_or("FACET_CLIENT_BIN", "facet-client"),
            selkies_bin: env_or("SELKIES_BIN", "selkies"),
            selkies_web_root: std::env::var("SELKIES_WEB_ROOT")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            xvfb_bin: env_or("XVFB_BIN", "Xvfb"),
            pulseaudio_bin: env_or("PULSEAUDIO_BIN", "pulseaudio"),
            runtime_dir: PathBuf::from(env_or("FACET_BRIDGE_RUNTIME_DIR", "/tmp/facet-web-bridge")),
            cache_dir: PathBuf::from(env_or(
                "FACET_BRIDGE_CACHE_DIR",
                "/var/cache/facet-web-bridge",
            )),
            max_sessions: env_or("FACET_BRIDGE_MAX_SESSIONS", "4")
                .parse()
                .unwrap_or(4)
                .max(1),
            default_idle_timeout_sec: env_or("FACET_BRIDGE_IDLE_TIMEOUT", "300")
                .parse()
                .unwrap_or(300)
                .max(30),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DepsStatus {
    pub xvfb: bool,
    pub pulseaudio: bool,
    pub facet_client: bool,
    pub selkies: bool,
    pub ready: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateSessionReq {
    pub key: String,
    pub facet_link: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    #[serde(default)]
    pub readonly: bool,
    pub idle_timeout_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub active: bool,
    pub session_id: String,
    pub key: String,
    pub status: &'static str,
    pub upstream: String,
    pub display: u32,
    pub resolution: Resolution,
    pub readonly: bool,
    pub last_active_at: u64,
    pub idle_timeout_sec: u64,
}

struct RunningSession {
    session_id: String,
    key: String,
    facet_link: String,
    display: u32,
    port: u16,
    width: u32,
    height: u32,
    readonly: bool,
    idle_timeout_sec: u64,
    last_active_instant: Instant,
    last_active_unix: u64,
    runtime_dir: PathBuf,
    pgids: Vec<i32>,
    xvfb: Child,
    pulse: Option<Child>,
    client: Child,
    selkies: Child,
}

impl RunningSession {
    fn view(&self) -> SessionView {
        SessionView {
            active: true,
            session_id: self.session_id.clone(),
            key: self.key.clone(),
            status: "ready",
            upstream: format!("http://127.0.0.1:{}", self.port),
            display: self.display,
            resolution: Resolution {
                width: self.width,
                height: self.height,
            },
            readonly: self.readonly,
            last_active_at: self.last_active_unix,
            idle_timeout_sec: self.idle_timeout_sec,
        }
    }

    fn is_alive(&mut self) -> bool {
        let ok = |c: &mut Child| matches!(c.try_wait(), Ok(None));
        ok(&mut self.xvfb) && ok(&mut self.client) && ok(&mut self.selkies)
    }

    fn touch(&mut self) {
        self.last_active_instant = Instant::now();
        self.last_active_unix = unix_now();
    }

    fn shutdown(&mut self) {
        for &pgid in self.pgids.iter().rev() {
            if pgid > 0 {
                unsafe {
                    libc::kill(-pgid, libc::SIGTERM);
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            let any_alive = matches!(self.selkies.try_wait(), Ok(None))
                || matches!(self.client.try_wait(), Ok(None))
                || matches!(self.xvfb.try_wait(), Ok(None))
                || self
                    .pulse
                    .as_mut()
                    .is_some_and(|p| matches!(p.try_wait(), Ok(None)));
            if !any_alive {
                break;
            }
            thread::sleep(Duration::from_millis(60));
        }
        for &pgid in self.pgids.iter().rev() {
            if pgid > 0 {
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
        let _ = self.selkies.kill();
        let _ = self.selkies.wait();
        let _ = self.client.kill();
        let _ = self.client.wait();
        if let Some(p) = self.pulse.as_mut() {
            let _ = p.kill();
            let _ = p.wait();
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
        let _ = fs::remove_dir_all(&self.runtime_dir);
    }
}

impl Drop for RunningSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, RunningSession>,
    starting: HashSet<String>,
    reserved_displays: HashSet<u32>,
}

pub struct SessionManager {
    cfg: BridgeConfig,
    deps: DepsStatus,
    state: Mutex<State>,
    cv: Condvar,
}

struct StartGuard<'a> {
    mgr: &'a SessionManager,
    key: String,
    display: u32,
    armed: bool,
}

impl<'a> StartGuard<'a> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut st = self.mgr.state.lock().unwrap_or_else(|e| e.into_inner());
            st.starting.remove(&self.key);
            st.reserved_displays.remove(&self.display);
            self.mgr.cv.notify_all();
        }
    }
}

impl SessionManager {
    pub fn new(cfg: BridgeConfig) -> Arc<Self> {
        let _ = fs::create_dir_all(&cfg.runtime_dir);
        let _ = fs::create_dir_all(&cfg.cache_dir);
        let deps = probe_deps(&cfg);
        Arc::new(Self {
            cfg,
            deps,
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        })
    }

    pub fn spawn_reaper(self: &Arc<Self>) {
        let me = Arc::clone(self);
        thread::Builder::new()
            .name("bridge-reaper".into())
            .spawn(move || loop {
                thread::sleep(Duration::from_secs(10));
                me.reap_once();
            })
            .expect("spawn bridge-reaper");
    }

    pub fn reap_once(&self) {
        let mut to_drop = Vec::new();
        {
            let mut guard = self.state.lock().unwrap();
            let keys: Vec<String> = guard.sessions.keys().cloned().collect();
            for k in keys {
                let stale = if let Some(s) = guard.sessions.get_mut(&k) {
                    !s.is_alive()
                        || s.last_active_instant.elapsed()
                            >= Duration::from_secs(s.idle_timeout_sec)
                } else {
                    false
                };
                if stale {
                    if let Some(s) = guard.sessions.remove(&k) {
                        eprintln!(
                            "[facet-web-bridge] reaping session {} (key={})",
                            s.session_id, s.key
                        );
                        to_drop.push(s);
                    }
                }
            }
        }
        drop(to_drop);
    }

    pub fn deps_status(&self) -> DepsStatus {
        self.deps.clone()
    }

    pub fn max_sessions(&self) -> usize {
        self.cfg.max_sessions
    }

    pub fn list(&self) -> Vec<SessionView> {
        let mut guard = self.state.lock().unwrap();
        let mut out = Vec::new();
        for s in guard.sessions.values_mut() {
            if s.is_alive() {
                out.push(s.view());
            }
        }
        out
    }

    pub fn get_and_touch(&self, key: &str) -> Option<SessionView> {
        let mut guard = self.state.lock().unwrap();
        if let Some(s) = guard.sessions.get_mut(key) {
            if s.is_alive() {
                s.touch();
                return Some(s.view());
            }
        }
        guard.sessions.remove(key);
        None
    }

    pub fn touch(&self, key: &str) -> bool {
        let mut guard = self.state.lock().unwrap();
        if let Some(s) = guard.sessions.get_mut(key) {
            if s.is_alive() {
                s.touch();
                return true;
            }
            guard.sessions.remove(key);
        }
        false
    }

    pub fn delete(&self, key: &str) -> bool {
        let removed = {
            let mut guard = self.state.lock().unwrap();
            guard.sessions.remove(key)
        };
        if let Some(mut s) = removed {
            eprintln!(
                "[facet-web-bridge] stopping session {} (key={})",
                s.session_id, s.key
            );
            s.shutdown();
            true
        } else {
            false
        }
    }

    pub fn shutdown_all(&self) {
        let drained: Vec<RunningSession> = {
            let mut guard = self.state.lock().unwrap();
            guard.sessions.drain().map(|(_, v)| v).collect()
        };
        for mut s in drained {
            s.shutdown();
        }
    }

    pub fn create_or_reuse(
        self: &Arc<Self>,
        req: CreateSessionReq,
    ) -> Result<SessionView, (u16, &'static str, String)> {
        let manager = self.clone();
        let key = req.key.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        thread::Builder::new()
            .name("bridge-supervisor".into())
            .spawn(move || {
                let result = manager.start_session(req);
                let session = result.as_ref().ok().map(|v| v.session_id.clone());
                if tx.send(result).is_err() {
                    manager.delete(&key);
                    return;
                }
                if let Some(session) = session {
                    loop {
                        let exists = manager
                            .state
                            .lock()
                            .unwrap()
                            .sessions
                            .get(&key)
                            .is_some_and(|s| s.session_id == session);
                        if !exists {
                            break;
                        }
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
            .map_err(|e| (500, "SPAWN_SUPERVISOR_FAILED", e.to_string()))?;
        rx.recv()
            .map_err(|e| (500, "SUPERVISOR_FAILED", e.to_string()))?
    }

    fn start_session(
        &self,
        req: CreateSessionReq,
    ) -> Result<SessionView, (u16, &'static str, String)> {
        let key = sanitize_key(&req.key).ok_or_else(|| {
            (
                400,
                "INVALID_KEY",
                "session key must be 1..64 ASCII alnum/._- chars".into(),
            )
        })?;
        let link = Link::parse(req.facet_link.trim())
            .ok_or_else(|| (400, "INVALID_FACET_LINK", "invalid facet:// link".into()))?;
        let canonical_link = link.to_url();

        let width = req
            .width
            .unwrap_or(DEFAULT_WIDTH)
            .clamp(MIN_WIDTH, MAX_WIDTH);
        let height = req
            .height
            .unwrap_or(DEFAULT_HEIGHT)
            .clamp(MIN_HEIGHT, MAX_HEIGHT);
        let idle_timeout_sec = req
            .idle_timeout_sec
            .unwrap_or(self.cfg.default_idle_timeout_sec)
            .clamp(30, 86400);

        let deps = self.deps_status();
        if !deps.ready {
            return Err((
                503,
                "BRIDGE_DEPS_MISSING",
                format!(
                    "missing required binaries (xvfb={}, facet-client={}, selkies={})",
                    deps.xvfb, deps.facet_client, deps.selkies
                ),
            ));
        }

        // Fast path & atomic reservation:
        // - If another request is already starting `key`, wait for it and reuse.
        // - Reuse existing session only when link, readonly, and resolution match.
        // - Reserve `key` + `display` under the lock so concurrent creates cannot
        //   collide on displays or exceed `max_sessions`.
        let old_to_drop: Option<RunningSession>;
        let display: u32;
        {
            let mut st = self.state.lock().unwrap();
            while st.starting.contains(&key) {
                st = self.cv.wait(st).unwrap();
            }
            if let Some(existing) = st.sessions.get_mut(&key) {
                if existing.is_alive()
                    && existing.facet_link == canonical_link
                    && existing.readonly == req.readonly
                    && existing.width == width
                    && existing.height == height
                {
                    existing.idle_timeout_sec = idle_timeout_sec;
                    existing.touch();
                    return Ok(existing.view());
                }
                old_to_drop = st.sessions.remove(&key);
            } else {
                old_to_drop = None;
            }
            if st.sessions.len() + st.starting.len() >= self.cfg.max_sessions {
                drop(st);
                drop(old_to_drop);
                return Err((
                    429,
                    "MAX_SESSIONS_REACHED",
                    format!("max_sessions ({}) reached", self.cfg.max_sessions),
                ));
            }
            let mut used_displays: HashSet<u32> = st.sessions.values().map(|s| s.display).collect();
            used_displays.extend(st.reserved_displays.iter().copied());
            let Some(d) = alloc_display(&used_displays) else {
                drop(st);
                drop(old_to_drop);
                return Err((
                    503,
                    "NO_FREE_DISPLAY",
                    "no free X11 display in :100..:199".into(),
                ));
            };
            display = d;
            st.starting.insert(key.clone());
            st.reserved_displays.insert(display);
        }
        let mut start_guard = StartGuard {
            mgr: self,
            key: key.clone(),
            display,
            armed: true,
        };
        drop(old_to_drop);

        let port = alloc_loopback_port().ok_or_else(|| {
            (
                503,
                "NO_FREE_PORT",
                "failed to allocate loopback port".into(),
            )
        })?;

        let session_id = format!(
            "ws_{:x}_{}",
            unix_now(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        );
        let runtime_dir = self.cfg.runtime_dir.join(&session_id);
        let pulse_dir = runtime_dir.join("pulse");
        fs::create_dir_all(&pulse_dir)
            .map_err(|e| (500, "IO_ERROR", format!("create runtime dir: {e}")))?;
        let _ = fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700));

        let mut pgids = Vec::new();

        // 1 & 2. Start Xvfb and isolated PulseAudio in parallel to cut cold-start latency.
        let mut xvfb_cmd = Command::new(&self.cfg.xvfb_bin);
        xvfb_cmd
            .args([
                &format!(":{display}"),
                "-screen",
                "0",
                &format!("{width}x{height}x24"),
                "-nolisten",
                "tcp",
                "+extension",
                "RANDR",
                "-ac",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_isolated_child(&mut xvfb_cmd);
        let mut xvfb = xvfb_cmd
            .spawn()
            .map_err(|e| (500, "SPAWN_XVFB_FAILED", format!("spawn Xvfb: {e}")))?;
        pgids.push(xvfb.id() as i32);

        let pulse_sock = pulse_dir.join("native");
        let pulse_server = format!("unix:{}", pulse_sock.display());
        let mut pulse_child: Option<Child> = None;
        if deps.pulseaudio {
            let mut pa_cmd = Command::new(&self.cfg.pulseaudio_bin);
            pa_cmd
                .args([
                    "--daemonize=no",
                    "--disallow-exit",
                    "--exit-idle-time=-1",
                    "-n",
                    "--log-target=stderr",
                    "-L",
                    "module-null-sink sink_name=output",
                    "-L",
                    &format!(
                        "module-native-protocol-unix socket={} auth-anonymous=1",
                        pulse_sock.display()
                    ),
                ])
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("HOME", &runtime_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_isolated_child(&mut pa_cmd);
            if let Ok(pa) = pa_cmd.spawn() {
                pgids.push(pa.id() as i32);
                pulse_child = Some(pa);
            }
        }

        let x_sock = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
        if !wait_for_path(&x_sock, Duration::from_secs(5), &mut xvfb) {
            kill_pgids(&pgids);
            let _ = xvfb.wait();
            if let Some(mut pa) = pulse_child {
                let _ = pa.wait();
            }
            let _ = fs::remove_dir_all(&runtime_dir);
            return Err((
                500,
                "XVFB_TIMEOUT",
                format!("Xvfb :{display} did not become ready"),
            ));
        }

        let mut pulse: Option<Child> = None;
        let mut audio_ok = false;
        if let Some(mut pa) = pulse_child {
            if wait_for_path(&pulse_sock, Duration::from_secs(3), &mut pa) {
                audio_ok = true;
                pulse = Some(pa);
            } else {
                let _ = pa.kill();
                let _ = pa.wait();
            }
        }

        // 3. Start Linux facet-client inside Xvfb (pass link via FACET_LINK env
        //    so tokens never appear in `ps`, and force SWGL under Xvfb to skip
        //    wasted EGL/llvmpipe probing).
        let mut client_cmd = Command::new(&self.cfg.facet_client_bin);
        client_cmd
            .args([
                "--width",
                &width.to_string(),
                "--height",
                &height.to_string(),
                "--set",
                "fullscreen=yes",
                "--set",
                "hidpi=no",
                "--set",
                "latency=no",
                "--set",
                "gpu=off",
                "--set",
                "clipboard=yes",
                "--set",
                if audio_ok { "audio=yes" } else { "audio=no" },
            ])
            .env("FACET_LINK", &canonical_link)
            .env("DISPLAY", format!(":{display}"))
            .env("XDG_CACHE_HOME", &self.cfg.cache_dir)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if audio_ok {
            client_cmd
                .env("PULSE_SERVER", &pulse_server)
                .env("PULSE_SINK", "output");
        }
        configure_isolated_child(&mut client_cmd);
        let mut client = match client_cmd.spawn() {
            Ok(c) => {
                pgids.push(c.id() as i32);
                c
            }
            Err(e) => {
                kill_pgids(&pgids);
                let _ = xvfb.wait();
                if let Some(mut p) = pulse {
                    let _ = p.wait();
                }
                let _ = fs::remove_dir_all(&runtime_dir);
                return Err((
                    500,
                    "SPAWN_CLIENT_FAILED",
                    format!("spawn facet-client: {e}"),
                ));
            }
        };

        // 4. Start Selkies bound only to 127.0.0.1:<port>
        let mut selkies_cmd = Command::new(&self.cfg.selkies_bin);
        selkies_cmd
            .args([
                "--addr",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--enable-basic-auth=false",
                "--enable-https=false",
                "--enable-resize",
                "false",
                "--enable-clipboard",
                "true",
                "--gamepad-enabled",
                "false",
                "--microphone-enabled",
                "false",
                "--webcam-enabled",
                "false",
                "--printing-enabled",
                "false",
                "--allowed-origins",
                "*",
            ])
            .env("DISPLAY", format!(":{display}"))
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("SELKIES_ENABLE_BASIC_AUTH", "false")
            .env("SELKIES_ENABLE_HTTPS", "false")
            .env("SELKIES_COMMAND_ENABLED", "false")
            .env("SELKIES_ENABLE_RESIZE", "false")
            .env("SELKIES_ENABLE_CLIPBOARD", "true")
            .env("SELKIES_ALLOWED_ORIGINS", "*")
            .env("SELKIES_FRAME_ANCESTORS", "*")
            .env("SELKIES_IS_MANUAL_RESOLUTION_MODE", "true")
            .env("SELKIES_MANUAL_WIDTH", width.to_string())
            .env("SELKIES_MANUAL_HEIGHT", height.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(web_root) = &self.cfg.selkies_web_root {
            selkies_cmd.env("SELKIES_WEB_ROOT", web_root);
        }
        if audio_ok {
            selkies_cmd
                .env("PULSE_SERVER", &pulse_server)
                .env("SELKIES_AUDIO_ENABLED", "true")
                .env("SELKIES_AUDIO_DEVICE", "output.monitor");
        } else {
            selkies_cmd.env("SELKIES_AUDIO_ENABLED", "false");
        }
        if req.readonly {
            selkies_cmd.env("SELKIES_ENABLE_INPUT", "false");
        }
        configure_isolated_child(&mut selkies_cmd);
        let mut selkies = match selkies_cmd.spawn() {
            Ok(s) => {
                pgids.push(s.id() as i32);
                s
            }
            Err(e) => {
                kill_pgids(&pgids);
                let _ = client.wait();
                let _ = xvfb.wait();
                if let Some(mut p) = pulse {
                    let _ = p.wait();
                }
                let _ = fs::remove_dir_all(&runtime_dir);
                return Err((500, "SPAWN_SELKIES_FAILED", format!("spawn selkies: {e}")));
            }
        };

        if !wait_for_tcp_port(port, Duration::from_secs(15), &mut selkies, &mut client) {
            kill_pgids(&pgids);
            let _ = selkies.wait();
            let _ = client.wait();
            let _ = xvfb.wait();
            if let Some(mut p) = pulse {
                let _ = p.wait();
            }
            let _ = fs::remove_dir_all(&runtime_dir);
            return Err((
                504,
                "SELKIES_START_TIMEOUT",
                format!("selkies did not listen on 127.0.0.1:{port}"),
            ));
        }

        let session = RunningSession {
            session_id: session_id.clone(),
            key: key.clone(),
            facet_link: canonical_link,
            display,
            port,
            width,
            height,
            readonly: req.readonly,
            idle_timeout_sec,
            last_active_instant: Instant::now(),
            last_active_unix: unix_now(),
            runtime_dir,
            pgids,
            xvfb,
            pulse,
            client,
            selkies,
        };
        let view = session.view();
        eprintln!(
            "[facet-web-bridge] started session {} (key={}, display=:{}, port={})",
            session_id, key, display, port
        );
        {
            let mut st = self.state.lock().unwrap();
            st.starting.remove(&key);
            st.reserved_displays.remove(&display);
            st.sessions.insert(key, session);
            start_guard.disarm();
            self.cv.notify_all();
        }
        Ok(view)
    }
}

fn probe_deps(cfg: &BridgeConfig) -> DepsStatus {
    let xvfb = bin_exists(&cfg.xvfb_bin);
    let pulseaudio = bin_exists(&cfg.pulseaudio_bin);
    let facet_client = bin_exists(&cfg.facet_client_bin);
    let selkies = bin_exists(&cfg.selkies_bin);
    DepsStatus {
        xvfb,
        pulseaudio,
        facet_client,
        selkies,
        ready: xvfb && facet_client && selkies,
    }
}

fn configure_isolated_child(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            #[cfg(target_os = "linux")]
            {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            Ok(())
        });
    }
}

fn kill_pgids(pgids: &[i32]) {
    for &pgid in pgids.iter().rev() {
        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

fn wait_for_path(path: &Path, timeout: Duration, child: &mut Child) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        if !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
    path.exists()
}

fn wait_for_tcp_port(
    port: u16,
    timeout: Duration,
    selkies: &mut Child,
    client: &mut Child,
) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return true;
        }
        if !matches!(selkies.try_wait(), Ok(None)) || !matches!(client.try_wait(), Ok(None)) {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

fn alloc_display(used: &HashSet<u32>) -> Option<u32> {
    for d in MIN_DISPLAY..=MAX_DISPLAY {
        if used.contains(&d) {
            continue;
        }
        let sock = format!("/tmp/.X11-unix/X{d}");
        let lock = format!("/tmp/.X{d}-lock");
        if !Path::new(&sock).exists() && !Path::new(&lock).exists() {
            return Some(d);
        }
    }
    None
}

fn alloc_loopback_port() -> Option<u16> {
    let l = TcpListener::bind("127.0.0.1:0").ok()?;
    Some(l.local_addr().ok()?.port())
}

pub fn sanitize_key(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && !s.starts_with('.')
        && !s.contains("..")
    {
        Some(s.to_string())
    } else {
        None
    }
}

pub fn bin_exists(name_or_path: &str) -> bool {
    let p = Path::new(name_or_path);
    if p.components().count() > 1 {
        return p.is_file();
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(name_or_path).is_file() {
                return true;
            }
        }
    }
    false
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_session_keys() {
        assert_eq!(sanitize_key("p_abc-123.ok"), Some("p_abc-123.ok".into()));
        assert_eq!(sanitize_key(""), None);
        assert_eq!(sanitize_key("../etc"), None);
        assert_eq!(sanitize_key("a/b"), None);
        assert_eq!(sanitize_key("a b"), None);
    }

    #[test]
    fn allocates_loopback_port() {
        let p = alloc_loopback_port().unwrap();
        assert!(p > 0);
    }
}
