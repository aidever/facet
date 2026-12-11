/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Everything together: the local store, one control connection per
//! server (made on first use, remade when it drops) and the viewer windows
//! this process opened. This is what the manager app and the HTTP API use.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Child;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::control::{Control, GenerateOptions};
use crate::store::{now_ms, DataSnapshot, Profile, Server, Store};
use crate::viewer;
use crate::{Error, Result};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewerInfo {
    pub pid: u32,
    pub server: String,
    pub server_name: String,
    /// The profile whose browser it shows; none: the one launched last.
    #[serde(default)]
    pub profile: Option<String>,
    /// Unix ms.
    pub started: u64,
}

/// What syncing a profile's browser data is doing or did last.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncStatus {
    /// `download` (server to here), `upload` (here to server), or empty
    /// when idle.
    pub active: String,
    pub done: u64,
    pub total: u64,
    pub server: String,
    /// Unix ms of the last attempt, and its error if it failed.
    pub last_attempt: u64,
    pub error: Option<String>,
}

pub struct Manager {
    store: Store,
    conns: Mutex<HashMap<String, Arc<Control>>>,
    /// Per-server single-flight lock so concurrent requests (e.g. `/info` + `/history`)
    /// share a single TCP+TLS handshake instead of opening duplicate connections.
    connecting: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    viewers: Mutex<Vec<(Child, ViewerInfo)>>,
    viewer_binary: Mutex<Option<PathBuf>>,
    sync: Mutex<HashMap<String, SyncStatus>>,
}

impl Manager {
    pub fn new(store: Store) -> Manager {
        Manager {
            store,
            conns: Mutex::new(HashMap::new()),
            connecting: Mutex::new(HashMap::new()),
            viewers: Mutex::new(Vec::new()),
            viewer_binary: Mutex::new(None),
            sync: Mutex::new(HashMap::new()),
        }
    }

    /// With the store in the per-user default directory.
    pub fn open_default() -> Result<Manager> {
        Ok(Manager::new(Store::open(Store::default_dir())?))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The viewer program to start (default: [`viewer::find_binary`]).
    pub fn set_viewer_binary(&self, p: Option<PathBuf>) {
        *self.viewer_binary.lock().unwrap() = p;
    }

    /// The control connection to a server, connecting if needed (single-flight per server).
    pub fn control(&self, server_id: &str) -> Result<Arc<Control>> {
        if let Some(c) = self.conns.lock().unwrap().get(server_id).filter(|c| c.is_alive()) {
            return Ok(c.clone());
        }
        let gate = {
            let mut m = self.connecting.lock().unwrap();
            m.entry(server_id.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
        };
        let _guard = gate.lock().unwrap();
        if let Some(c) = self.conns.lock().unwrap().get(server_id).filter(|c| c.is_alive()) {
            return Ok(c.clone());
        }
        let server = self.store.server(server_id)?;
        // Connecting takes a moment; held only under the per-server gate, not the global map.
        let c = Arc::new(Control::connect(&server.parsed_link()?)?);
        self.conns.lock().unwrap().insert(server_id.to_string(), c.clone());
        Ok(c)
    }

    pub fn disconnect(&self, server_id: &str) {
        self.conns.lock().unwrap().remove(server_id);
        self.connecting.lock().unwrap().remove(server_id);
    }

    pub fn remove_server(&self, server_id: &str) -> Result<()> {
        self.disconnect(server_id);
        self.store.remove_server(server_id)
    }

    /// The server a profile launches on: `server_id`, else the profile's,
    /// else the only one.
    fn pick_server(&self, p: &Profile, server_id: Option<&str>) -> Result<Server> {
        let servers = self.store.servers()?;
        let want = server_id.filter(|s| !s.is_empty()).or(Some(p.server.as_str()).filter(|s| !s.is_empty()));
        match want {
            Some(id) => servers.into_iter().find(|s| s.id == id).ok_or_else(|| Error::NotFound(format!("no server {id}"))),
            None if servers.len() == 1 => Ok(servers.into_iter().next().unwrap()),
            None if servers.is_empty() => Err(Error::Invalid("add a server first".into())),
            None => Err(Error::Invalid("choose the server to launch on".into())),
        }
    }

    /// Sends the profile's fingerprint to the server, which starts a browser
    /// for it next to the others (or restarts its browser with it); then
    /// opens a viewer window for that browser (or keeps the open one: it
    /// reconnects by itself).
    pub fn launch(&self, profile_id: &str, server_id: Option<&str>, open_viewer: bool) -> Result<Option<ViewerInfo>> {
        let p = self.store.profile(profile_id)?;
        let server = self.pick_server(&p, server_id)?;
        self.restore_if_missing(&p.id, &server)?;
        self.control(&server.id)?.launch(&p.to_launch())?;
        self.store.mark_launched(&p.id, &server.id)?;
        if !open_viewer {
            return Ok(None);
        }
        if let Some(v) = self.viewers().into_iter().find(|v| v.server == server.id && v.profile.as_deref() == Some(p.id.as_str())) {
            return Ok(Some(v));
        }
        self.open_viewer(&server.id, Some(&p.id)).map(Some)
    }

    // Browser data sync.

    /// Sync status of every profile that synced (or tried) since start.
    pub fn sync_status(&self) -> HashMap<String, SyncStatus> {
        self.sync.lock().unwrap().clone()
    }

    /// Marks a profile busy for `what`; an error if it already is.
    fn begin_sync(&self, profile: &str, what: &str, server: &str) -> Result<()> {
        let mut m = self.sync.lock().unwrap();
        let st = m.entry(profile.to_string()).or_default();
        if !st.active.is_empty() {
            return Err(Error::Invalid(format!("the browser data of this profile is already being synced ({})", st.active)));
        }
        *st = SyncStatus { active: what.into(), server: server.into(), last_attempt: now_ms(), ..Default::default() };
        Ok(())
    }

    fn end_sync<T>(&self, profile: &str, r: &Result<T>) {
        if let Some(st) = self.sync.lock().unwrap().get_mut(profile) {
            st.active.clear();
            st.error = r.as_ref().err().map(|e| e.to_string());
        }
    }

    fn sync_progress(&self, profile: &str) -> impl Fn(u64, u64) + Sync + '_ {
        let profile = profile.to_string();
        move |done, total| {
            if let Some(st) = self.sync.lock().unwrap().get_mut(&profile) {
                st.done = done;
                st.total = total;
            }
        }
    }

    /// The server whose copy of a profile's data counts: `server_id`, else
    /// the one it launched on last.
    fn data_server(&self, p: &Profile, server_id: Option<&str>) -> Result<Server> {
        self.pick_server(p, server_id)
    }

    /// Copies a profile's browser data from the server to this computer
    /// (the copy before is kept as the previous one).
    pub fn pull_data(&self, profile_id: &str, server_id: Option<&str>) -> Result<DataSnapshot> {
        let p = self.store.profile(profile_id)?;
        let server = self.data_server(&p, server_id)?;
        self.begin_sync(&p.id, "download", &server.id)?;
        let r = (|| {
            let c = self.control(&server.id)?;
            let tmp = self.store.data_temp_path(&p.id)?;
            let start = std::time::Instant::now();
            let a = c.download_data(&p.id, &tmp, &self.sync_progress(&p.id));
            let a = match a {
                Ok(a) => a,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
            };
            self.store.save_data(
                &p.id,
                DataSnapshot {
                    time: now_ms(),
                    size: a.size,
                    sha256: a.sha256,
                    files: a.files,
                    server: server.id.clone(),
                    server_name: server.name.clone(),
                    took_ms: start.elapsed().as_millis() as u64,
                    previous: None,
                },
            )
        })();
        self.end_sync(&p.id, &r);
        r
    }

    /// Sends this computer's copy of a profile's browser data to a server,
    /// replacing what it has there (its browser, if running, restarts).
    pub fn push_data(&self, profile_id: &str, server_id: Option<&str>) -> Result<()> {
        let p = self.store.profile(profile_id)?;
        let server = self.data_server(&p, server_id)?;
        self.push_to(&p.id, &server)
    }

    fn push_to(&self, profile_id: &str, server: &Server) -> Result<()> {
        if self.store.data(profile_id)?.is_none() {
            return Err(Error::NotFound("this profile has no browser data copy on this computer; sync it first".into()));
        }
        self.begin_sync(profile_id, "upload", &server.id)?;
        let r = (|| {
            let path = self.store.data_path(profile_id)?;
            self.control(&server.id)?.upload_data(profile_id, &path, &self.sync_progress(profile_id))
        })();
        self.end_sync(profile_id, &r);
        r
    }

    /// Before a launch: sends the local copy when the server lacks the
    /// profile's data, or has data older than a copy made on another
    /// server (the profile moved).
    fn restore_if_missing(&self, profile_id: &str, server: &Server) -> Result<()> {
        if !self.store.settings()?.sync.restore_on_launch {
            return Ok(());
        }
        let Some(snap) = self.store.data(profile_id)? else { return Ok(()) };
        let remote = match self.control(&server.id)?.profiles() {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        let needed = match remote.iter().find(|r| r.id == profile_id) {
            None => true,
            Some(r) => snap.server != server.id && snap.time > r.modified,
        };
        if !needed {
            return Ok(());
        }
        self.push_to(profile_id, server).map_err(|e| match e {
            Error::Unsupported(m) => Error::Unsupported(m),
            e => Error::Invalid(format!("restoring the browser data on {} failed: {e}", server.name)),
        })
    }

    /// One round of automatic sync: copies the data of profiles whose copy
    /// is older than the interval and that ran since (or are running).
    /// Answers how many were copied.
    pub fn auto_sync_once(&self, force: bool) -> usize {
        let Ok(settings) = self.store.settings() else { return 0 };
        if !force && (!settings.sync.auto || settings.sync.interval_min == 0) {
            return 0;
        }
        let interval = u64::from(settings.sync.interval_min.max(1)) * 60_000;
        let (Ok(servers), Ok(profiles)) = (self.store.servers(), self.store.profiles()) else { return 0 };
        let mut n = 0;
        for server in servers {
            let mine: Vec<&Profile> = profiles.iter().filter(|p| p.server == server.id && p.last_launched > 0).collect();
            if mine.is_empty() {
                continue;
            }
            let Ok(c) = self.control(&server.id) else { continue };
            let (Ok(remote), Ok(info)) = (c.profiles(), c.info()) else { continue };
            let now = now_ms();
            for p in mine {
                let Some(r) = remote.iter().find(|r| r.id == p.id) else { continue };
                let snap = self.store.data(&p.id).ok().flatten();
                let tried = self.sync.lock().unwrap().get(&p.id).map_or(0, |s| s.last_attempt);
                let running = info.browsers.iter().any(|b| b.profile.id == p.id && b.state != "stopped");
                let due = match &snap {
                    None => true,
                    Some(s) => force || (now.saturating_sub(s.time) >= interval && (running || r.modified > s.time || s.server != server.id)),
                };
                if due && (force || now.saturating_sub(tried) >= interval.min(10 * 60_000)) && self.pull_data(&p.id, Some(&server.id)).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }

    /// Runs [`Manager::auto_sync_once`] every minute, for the life of the
    /// process.
    pub fn spawn_auto_sync(self: &Arc<Self>) {
        let m = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("facet-sync".into()).spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let Some(m) = m.upgrade() else { return };
            m.auto_sync_once(false);
        });
    }

    /// A new main token for a server: the stored link is updated and open
    /// viewer windows of that server are reopened with it.
    pub fn rotate_token(&self, server_id: &str) -> Result<Server> {
        let mut server = self.store.server(server_id)?;
        let link = self.control(server_id)?.rotate_token()?;
        server.link = link;
        let server = self.store.update_server(&server)?;
        self.disconnect(server_id);
        let open: Vec<ViewerInfo> = self.viewers().into_iter().filter(|v| v.server == server_id).collect();
        for v in open {
            let _ = self.close_viewer(v.pid);
            let _ = self.open_viewer(server_id, v.profile.as_deref());
        }
        Ok(server)
    }

    /// Makes a fingerprint on the server and stores it as a new profile.
    pub fn generate_profile(&self, server_id: &str, o: &GenerateOptions, name: &str, url: &str) -> Result<Profile> {
        let fp = self.control(server_id)?.generate(o)?;
        self.store.save_profile(&Profile {
            name: name.to_string(),
            server: server_id.to_string(),
            proxy: o.proxy.clone().unwrap_or_default(),
            url: url.to_string(),
            fingerprint: fp,
            ..Default::default()
        })
    }

    /// A new fingerprint for an existing profile (same id: the browser data
    /// on the server stays).
    pub fn regenerate(&self, profile_id: &str, server_id: Option<&str>, o: &GenerateOptions) -> Result<Profile> {
        let mut p = self.store.profile(profile_id)?;
        let server = self.pick_server(&p, server_id)?;
        p.fingerprint = self.control(&server.id)?.generate(o)?;
        if let Some(proxy) = &o.proxy {
            p.proxy = proxy.clone();
        }
        self.store.save_profile(&p)
    }

    /// A viewer window for the browser of `profile` (none: the one launched
    /// last) on a server.
    pub fn open_viewer(&self, server_id: &str, profile: Option<&str>) -> Result<ViewerInfo> {
        let server = self.store.server(server_id)?;
        let link = server.parsed_link()?.with_profile(profile);
        let bin = self
            .viewer_binary
            .lock()
            .unwrap()
            .clone()
            .or_else(viewer::find_binary)
            .ok_or_else(|| Error::NotFound("facet-client (the viewer) not found; set FACET_CLIENT to its path".into()))?;
        let opts = self.store.settings()?.viewer;
        let log = self.store.dir().join("viewer.log");
        // Keep it small: start over past 4 MB.
        if std::fs::metadata(&log).map(|m| m.len() > 4 << 20).unwrap_or(false) {
            let _ = std::fs::remove_file(&log);
        }
        let title = match profile.and_then(|id| self.store.profile(id).ok()) {
            Some(p) if !p.name.is_empty() => format!("{} · {}", p.name, server.name),
            _ => server.name.clone(),
        };
        let child = viewer::spawn(&bin, &link, &opts, &title, Some(&log))?;
        let info = ViewerInfo {
            pid: child.id(),
            server: server.id.clone(),
            server_name: server.name.clone(),
            profile: profile.map(str::to_owned),
            started: now_ms(),
        };
        self.viewers.lock().unwrap().push((child, info.clone()));
        Ok(info)
    }

    /// Viewer windows still open.
    pub fn viewers(&self) -> Vec<ViewerInfo> {
        let mut v = self.viewers.lock().unwrap();
        v.retain_mut(|(c, _)| matches!(c.try_wait(), Ok(None)));
        v.iter().map(|(_, i)| i.clone()).collect()
    }

    pub fn close_viewer(&self, pid: u32) -> Result<()> {
        let mut v = self.viewers.lock().unwrap();
        let i = v.iter().position(|(_, i)| i.pid == pid).ok_or_else(|| Error::NotFound(format!("no viewer {pid}")))?;
        let (mut c, _) = v.remove(i);
        let _ = c.kill();
        let _ = c.wait();
        Ok(())
    }

    /// Closes all viewer windows (e.g. when the application quits).
    pub fn close_all_viewers(&self) {
        for (mut c, _) in self.viewers.lock().unwrap().drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
