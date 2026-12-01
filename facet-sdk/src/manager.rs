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
use crate::store::{now_ms, Profile, Server, Store};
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

pub struct Manager {
    store: Store,
    conns: Mutex<HashMap<String, Arc<Control>>>,
    viewers: Mutex<Vec<(Child, ViewerInfo)>>,
    viewer_binary: Mutex<Option<PathBuf>>,
}

impl Manager {
    pub fn new(store: Store) -> Manager {
        Manager { store, conns: Mutex::new(HashMap::new()), viewers: Mutex::new(Vec::new()), viewer_binary: Mutex::new(None) }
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

    /// The control connection to a server, connecting if needed.
    pub fn control(&self, server_id: &str) -> Result<Arc<Control>> {
        if let Some(c) = self.conns.lock().unwrap().get(server_id).filter(|c| c.is_alive()) {
            return Ok(c.clone());
        }
        let server = self.store.server(server_id)?;
        // Connecting takes a moment; not under the lock.
        let c = Arc::new(Control::connect(&server.parsed_link()?)?);
        self.conns.lock().unwrap().insert(server_id.to_string(), c.clone());
        Ok(c)
    }

    pub fn disconnect(&self, server_id: &str) {
        self.conns.lock().unwrap().remove(server_id);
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
