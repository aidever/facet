/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The browsers of this server: one per launched profile, each with its own
//! replay log, sound, downloads and run directory. The launched profiles
//! (`STATE/running.json`) start again with the server.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use facet_proto::{frame, KIND_EVENT};
use serde_json::{json, Value};

use crate::browser::{self, Browser, Config};
use crate::files;
use crate::hub::Shared;
use crate::profile::{self, Generator, DEFAULT_ID};

struct Entry {
    browser: Arc<Browser>,
    /// What the client launched (for `running.json`).
    launched: Value,
}

pub struct Browsers {
    map: Mutex<BTreeMap<String, Entry>>,
    /// The browser launched last: the one a client without `profile` sees.
    primary: Mutex<String>,
    pub max: usize,
    pub state: PathBuf,
    /// The command-line profile.
    pub default_cfg: Config,
    pub generator: Generator,
    audio: bool,
    max_log: usize,
}

impl Browsers {
    pub fn new(state: PathBuf, default_cfg: Config, generator: Generator, audio: bool, max_log: usize, max: usize) -> Arc<Browsers> {
        Arc::new(Browsers {
            map: Mutex::new(BTreeMap::new()),
            primary: Mutex::new(DEFAULT_ID.into()),
            max: max.max(1),
            state,
            default_cfg,
            generator,
            audio,
            max_log,
        })
    }

    /// Starts the browsers that ran before (or the default one).
    pub fn restore(self: &Arc<Self>) {
        let saved: Vec<Value> = std::fs::read_to_string(self.state.join("running.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            // Before several browsers: the one launched last.
            .or_else(|| profile::load_active(&self.state).map(|p| vec![p]))
            .unwrap_or_default();
        // The primary was saved first; launch it last so it stays primary.
        for p in saved.iter().take(self.max).rev() {
            if let Err(e) = self.launch(p) {
                eprintln!("facet-server: profile {} cannot start again ({e})", p["id"].as_str().unwrap_or("?"));
            }
        }
        profile::clear_active(&self.state);
        if self.map.lock().unwrap().is_empty() {
            let _ = self.launch(&json!({"id": DEFAULT_ID}));
        }
    }

    pub fn primary_id(&self) -> String {
        self.primary.lock().unwrap().clone()
    }

    /// The browser of profile `id`; none: the primary one.
    pub fn get(&self, id: Option<&str>) -> Option<Arc<Browser>> {
        let id = id.map(str::to_owned).unwrap_or_else(|| self.primary_id());
        self.map.lock().unwrap().get(&id).map(|e| e.browser.clone())
    }

    /// `get`, or an error for the client.
    pub fn find(&self, id: Option<&str>) -> Result<Arc<Browser>, String> {
        self.get(id).ok_or_else(|| match id {
            Some(id) => format!("profile {id} has no browser on this server; launch it first"),
            None => "no browser is running; launch a profile".into(),
        })
    }

    /// All browsers, the primary first.
    pub fn all(&self) -> Vec<Arc<Browser>> {
        let primary = self.primary_id();
        let map = self.map.lock().unwrap();
        let mut v: Vec<Arc<Browser>> = map.get(&primary).map(|e| e.browser.clone()).into_iter().collect();
        v.extend(map.iter().filter(|(k, _)| **k != primary).map(|(_, e)| e.browser.clone()));
        v
    }

    pub fn running(&self) -> usize {
        self.map.lock().unwrap().values().filter(|e| !e.browser.paused()).count()
    }

    /// Launches profile `p` (`{"id", ...}`, see `profile::config_for`): a new
    /// browser next to the others, or the existing one restarted with it.
    pub fn launch(self: &Arc<Self>, p: &Value) -> Result<(), String> {
        let id = p["id"].as_str().unwrap_or("").to_string();
        let mut cfg = if id == DEFAULT_ID {
            self.default_cfg.clone()
        } else {
            profile::config_for(&self.default_cfg, &self.state, &self.generator, p)?
        };
        cfg.run_dir = self.state.join("run").join(&id);
        cfg.downloads = self.state.join("downloads").join(&id);
        let mut map = self.map.lock().unwrap();
        if let Some(e) = map.get_mut(&id) {
            cfg.pulse_server = e.browser.config().pulse_server;
            eprintln!("facet-server: profile {id} \"{}\" launched again; restarting its browser", cfg.profile_name);
            e.browser.reconfigure(cfg);
            e.launched = p.clone();
        } else {
            let running = map.values().filter(|e| !e.browser.paused()).count();
            if running >= self.max {
                return Err(format!(
                    "{running} browsers are running, the most this server allows (--max-browsers {}); stop one first",
                    self.max
                ));
            }
            // A stopped browser makes room for a running one.
            if map.len() >= self.max {
                if let Some(old) = map.iter().find(|(_, e)| e.browser.paused()).map(|(k, _)| k.clone()) {
                    if let Some(e) = map.remove(&old) {
                        e.browser.retire();
                    }
                }
            }
            eprintln!("facet-server: starting a browser for profile {id} \"{}\"", cfg.profile_name);
            let b = self.create(cfg);
            map.insert(id.clone(), Entry { browser: b, launched: p.clone() });
        }
        drop(map);
        *self.primary.lock().unwrap() = id;
        self.save();
        Ok(())
    }

    fn create(&self, mut cfg: Config) -> Arc<Browser> {
        let shared = Arc::new(Shared::new(self.max_log));
        if self.audio {
            cfg.pulse_server = crate::audio::start(&self.state.join("audio").join(&cfg.profile_id), shared.clone()).map(|a| a.server);
        }
        let streams = Arc::new(files::StreamDownloads::default());
        let on_event = Box::new(move |b: &Browser, v: Value| match v["t"].as_str() {
            Some("download") => files::send_download(b.shared.clone(), &b.config().downloads, v["path"].as_str().unwrap_or("")),
            Some("download-start") => streams.start(
                b.shared.clone(),
                b.config().downloads,
                v["id"].as_u64().unwrap_or(0),
                v["path"].as_str().unwrap_or(""),
                v["part"].as_str().unwrap_or(""),
                v["size"].as_u64().unwrap_or(0),
            ),
            Some("download-done") => streams.finish(v["id"].as_u64().unwrap_or(0), v["path"].as_str().unwrap_or("")),
            Some("download-cancel") => streams.cancel(v["id"].as_u64().unwrap_or(0)),
            Some("pick") if b.shared.lock().viewers.is_empty() => {
                b.send_input(&json!({"t": "picked", "id": v["id"], "paths": []}));
            }
            _ => b.shared.broadcast(Arc::new(frame(KIND_EVENT, v.to_string().as_bytes())), false),
        });
        let b = Arc::new(Browser::new(shared, cfg, on_event));
        let s = b.clone();
        thread::Builder::new().name("browser".into()).spawn(move || browser::supervise(s)).expect("browser thread");
        b
    }

    fn entry_id(&self, id: Option<&str>) -> Result<String, String> {
        let id = id.map(str::to_owned).unwrap_or_else(|| self.primary_id());
        if self.map.lock().unwrap().contains_key(&id) {
            Ok(id)
        } else {
            Err(format!("profile {id} has no browser on this server"))
        }
    }

    pub fn stop(&self, id: Option<&str>) -> Result<(), String> {
        self.find(id)?.pause();
        self.save();
        Ok(())
    }

    pub fn start(&self, id: Option<&str>) -> Result<(), String> {
        let b = self.find(id)?;
        if b.paused() && self.running() >= self.max {
            return Err(format!("{} browsers are running, the most this server allows; stop one first", self.max));
        }
        b.resume();
        self.save();
        Ok(())
    }

    /// Stops a browser and forgets it.
    pub fn close(&self, id: Option<&str>) -> Result<(), String> {
        let id = self.entry_id(id)?;
        let e = self.map.lock().unwrap().remove(&id);
        if let Some(e) = e {
            eprintln!("facet-server: closing the browser of profile {id}");
            e.browser.retire();
        }
        let mut primary = self.primary.lock().unwrap();
        if *primary == id {
            // The newest of the others, else the default (not started).
            *primary = self.map.lock().unwrap().keys().next().cloned().unwrap_or_else(|| DEFAULT_ID.into());
        }
        drop(primary);
        self.save();
        Ok(())
    }

    /// Whether profile `id`'s browser is running; a stopped one is closed
    /// (its profile is about to go).
    pub fn release(&self, id: &str) -> Result<(), String> {
        let b = self.map.lock().unwrap().get(id).map(|e| e.browser.clone());
        match b {
            Some(b) if !b.paused() => Err("the profile's browser is running; stop it first".into()),
            Some(_) => self.close(Some(id)),
            None => Ok(()),
        }
    }

    /// `STATE/running.json`: the running browsers' profiles, the primary first.
    fn save(&self) {
        let primary = self.primary_id();
        let map = self.map.lock().unwrap();
        let mut list: Vec<&Value> = Vec::new();
        if let Some(e) = map.get(&primary).filter(|e| !e.browser.paused()) {
            list.push(&e.launched);
        }
        list.extend(map.iter().filter(|(k, e)| **k != primary && !e.browser.paused()).map(|(_, e)| &e.launched));
        let path = self.state.join("running.json");
        let tmp = self.state.join("running.json.tmp");
        let text = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
        if crate::write_private(&tmp, text.as_bytes()).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
            eprintln!("facet-server: cannot write {}", path.display());
        }
    }

    /// Server shutdown: every browser quits (saving its session), within
    /// `limit`. `running.json` is kept as it is.
    pub fn shutdown(&self, limit: Duration) {
        let all = self.all();
        for b in &all {
            b.pause();
        }
        let end = Instant::now() + limit;
        thread::sleep(Duration::from_millis(500));
        while all.iter().any(|b| b.pid().is_some()) && Instant::now() < end {
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// The browsers for `info` / `stats`.
    pub fn json(&self, stats: &crate::sysstats::Stats) -> Vec<Value> {
        let per = stats.per_browser();
        self.all()
            .iter()
            .map(|b| {
                let mut v = b.to_json();
                let (cpu, rss) = per.get(&b.config().profile_id).copied().unwrap_or((0.0, 0));
                v["cpu"] = cpu.into();
                v["rss"] = rss.into();
                v
            })
            .collect()
    }
}
