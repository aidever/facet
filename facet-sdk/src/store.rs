/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Local data, all JSON in one directory (default: the per-user config
//! directory, `facet/manager`):
//!
//! - `servers.json`: servers and their links (secrets: the file is private),
//! - `profiles/ID.json`: one profile (fingerprint, proxy, start page...)
//!   each,
//! - `settings.json`.
//!
//! Fingerprints live here, on the client; a launch sends one to the server.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use facet_proto::Link;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::fingerprint::{Fingerprint, Summary};
use crate::{Error, Result};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    pub id: String,
    pub name: String,
    /// `facet://TOKEN@HOST:PORT?cert=...` (grants control of the browser).
    pub link: String,
    pub notes: String,
    /// Unix ms.
    pub added: u64,
}

impl Server {
    pub fn parsed_link(&self) -> Result<Link> {
        Link::parse(&self.link).ok_or_else(|| Error::Invalid(format!("server {}: not a valid facet:// link", self.name)))
    }

    /// `host:port`, without the secret parts of the link.
    pub fn address(&self) -> String {
        Link::parse(&self.link).map(|l| l.server).unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Letters, digits, `-` and `_`; names the profile's browser data on
    /// the server.
    pub id: String,
    pub name: String,
    pub group: String,
    pub tags: Vec<String>,
    pub notes: String,
    /// Server it launches on (id in `servers.json`).
    pub server: String,
    /// `http://[user:pass@]HOST:PORT` or `socks5://HOST:PORT`; empty: direct.
    pub proxy: String,
    /// Start page of a new browser profile.
    pub url: String,
    pub fingerprint: Fingerprint,
    /// Unix ms.
    pub created: u64,
    pub updated: u64,
    pub last_launched: u64,
}

impl Profile {
    pub fn summary(&self) -> Summary {
        self.fingerprint.summary()
    }

    pub fn to_launch(&self) -> crate::control::LaunchProfile {
        crate::control::LaunchProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            fingerprint: self.fingerprint.clone(),
            proxy: self.proxy.clone(),
            url: self.url.clone(),
        }
    }
}

/// How viewer windows start (`facet-client --set KEY=VALUE`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerOptions {
    pub hidpi: bool,
    pub cleartype: bool,
    pub audio: bool,
    pub clipboard: bool,
    pub fullscreen: bool,
    /// Show the latency (input -> server -> picture) in the window title.
    pub latency: bool,
    /// GPU rendering mode: `auto`, `on`, or `off` (SWGL).
    pub gpu: String,
}

impl Default for ViewerOptions {
    fn default() -> Self {
        ViewerOptions {
            hidpi: true,
            cleartype: cfg!(windows),
            audio: true,
            clipboard: true,
            fullscreen: false,
            latency: true,
            gpu: "auto".into(),
        }
    }
}

/// The local HTTP API (see `controller`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ControllerSettings {
    pub enabled: bool,
    pub listen: String,
    pub secret: String,
}

impl Default for ControllerSettings {
    fn default() -> Self {
        ControllerSettings { enabled: false, listen: "127.0.0.1:9095".into(), secret: String::new() }
    }
}

/// Keeping a copy of each profile's browser data (cookies, logins...) on
/// this computer, so that the profile can move to another server.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncSettings {
    /// Copy the data of profiles in use every `interval_min` minutes.
    pub auto: bool,
    pub interval_min: u32,
    /// When a profile launches on a server that lacks its data (or has
    /// older data than the copy made on another server), send the copy
    /// first.
    pub restore_on_launch: bool,
}

impl Default for SyncSettings {
    fn default() -> Self {
        SyncSettings { auto: true, interval_min: 30, restore_on_launch: true }
    }
}

/// The local copy of a profile's browser data.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DataSnapshot {
    /// When it was taken, Unix ms.
    pub time: u64,
    pub size: u64,
    pub sha256: String,
    pub files: u64,
    /// The server it came from.
    pub server: String,
    pub server_name: String,
    /// How long the download took, ms.
    pub took_ms: u64,
    /// The previous copy is kept too.
    pub previous: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub viewer: ViewerOptions,
    pub controller: ControllerSettings,
    pub sync: SyncSettings,
    /// Free-form settings of the application using the library.
    pub app: Value,
}

pub struct Store {
    dir: PathBuf,
    lock: Mutex<()>,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 12 random hex digits.
pub fn new_id() -> String {
    let mut b = [0u8; 6];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("random");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Writes through a temporary file; private (0600) on Unix.
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&tmp)?;
        std::io::Write::write_all(&mut f, data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Store {
    /// The per-user default directory.
    pub fn default_dir() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("facet").join("manager")
    }

    pub fn open(dir: impl Into<PathBuf>) -> Result<Store> {
        let dir = dir.into();
        std::fs::create_dir_all(dir.join("profiles"))?;
        std::fs::create_dir_all(dir.join("data"))?;
        Ok(Store { dir, lock: Mutex::new(()) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn read_json<T: for<'de> Deserialize<'de> + Default>(&self, name: &str) -> Result<T> {
        match std::fs::read_to_string(self.dir.join(name)) {
            Ok(s) => Ok(serde_json::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e.into()),
        }
    }

    // Servers.

    pub fn servers(&self) -> Result<Vec<Server>> {
        let _g = self.lock.lock().unwrap();
        self.read_json("servers.json")
    }

    pub fn server(&self, id: &str) -> Result<Server> {
        self.servers()?.into_iter().find(|s| s.id == id).ok_or_else(|| Error::NotFound(format!("no server {id}")))
    }

    fn save_servers(&self, v: &[Server]) -> Result<()> {
        write_atomic(&self.dir.join("servers.json"), serde_json::to_string_pretty(v)?.as_bytes())
    }

    /// Adds a server; `link` is what `facet-server link` prints.
    pub fn add_server(&self, name: &str, link: &str) -> Result<Server> {
        let l = Link::parse(link).ok_or_else(|| Error::Invalid("not a valid facet:// link (see: facet-server link)".into()))?;
        let _g = self.lock.lock().unwrap();
        let mut all: Vec<Server> = self.read_json("servers.json")?;
        if let Some(s) = all.iter().find(|s| Link::parse(&s.link).is_some_and(|x| x == l)) {
            return Ok(s.clone());
        }
        let s = Server {
            id: new_id(),
            name: if name.trim().is_empty() { l.server.clone() } else { name.trim().to_string() },
            link: l.to_url(),
            notes: String::new(),
            added: now_ms(),
        };
        all.push(s.clone());
        self.save_servers(&all)?;
        Ok(s)
    }

    pub fn update_server(&self, s: &Server) -> Result<Server> {
        Link::parse(&s.link).ok_or_else(|| Error::Invalid("not a valid facet:// link".into()))?;
        let _g = self.lock.lock().unwrap();
        let mut all: Vec<Server> = self.read_json("servers.json")?;
        let old = all.iter_mut().find(|x| x.id == s.id).ok_or_else(|| Error::NotFound(format!("no server {}", s.id)))?;
        *old = Server { added: old.added, ..s.clone() };
        let s = old.clone();
        self.save_servers(&all)?;
        Ok(s)
    }

    pub fn remove_server(&self, id: &str) -> Result<()> {
        let _g = self.lock.lock().unwrap();
        let mut all: Vec<Server> = self.read_json("servers.json")?;
        all.retain(|s| s.id != id);
        self.save_servers(&all)
    }

    // Profiles.

    fn profile_path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            return Err(Error::Invalid(format!("bad profile id {id:?}")));
        }
        Ok(self.dir.join("profiles").join(format!("{id}.json")))
    }

    /// All profiles, most recently used first.
    pub fn profiles(&self) -> Result<Vec<Profile>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(self.dir.join("profiles"))?.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json") {
                match std::fs::read_to_string(&p).map_err(Error::from).and_then(|s| Ok(serde_json::from_str::<Profile>(&s)?)) {
                    Ok(prof) => v.push(prof),
                    Err(e) => eprintln!("facet-sdk: {}: {e}", p.display()),
                }
            }
        }
        v.sort_by(|a: &Profile, b: &Profile| b.last_launched.max(b.updated).cmp(&a.last_launched.max(a.updated)));
        Ok(v)
    }

    pub fn profile(&self, id: &str) -> Result<Profile> {
        let s = std::fs::read_to_string(self.profile_path(id)?).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NotFound(format!("no profile {id}")),
            _ => e.into(),
        })?;
        Ok(serde_json::from_str(&s)?)
    }

    /// Creates (empty id) or replaces a profile; returns it as stored.
    pub fn save_profile(&self, p: &Profile) -> Result<Profile> {
        let mut p = p.clone();
        if p.id.is_empty() {
            p.id = new_id();
            p.created = now_ms();
        }
        if p.id == "default" {
            return Err(Error::Invalid("\"default\" is the server's own profile".into()));
        }
        if p.name.trim().is_empty() {
            p.name = format!("Profile {}", &p.id[..p.id.len().min(6)]);
        }
        if p.created == 0 {
            p.created = now_ms();
        }
        p.updated = now_ms();
        let _g = self.lock.lock().unwrap();
        write_atomic(&self.profile_path(&p.id)?, serde_json::to_string_pretty(&p)?.as_bytes())?;
        Ok(p)
    }

    pub(crate) fn mark_launched(&self, id: &str, server: &str) -> Result<()> {
        let mut p = self.profile(id)?;
        p.last_launched = now_ms();
        p.server = server.to_string();
        let _g = self.lock.lock().unwrap();
        write_atomic(&self.profile_path(id)?, serde_json::to_string_pretty(&p)?.as_bytes())
    }

    pub fn delete_profile(&self, id: &str) -> Result<()> {
        self.delete_data(id)?;
        match std::fs::remove_file(self.profile_path(id)?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// A copy under a new id (the server keeps separate browser data).
    pub fn clone_profile(&self, id: &str, name: Option<&str>) -> Result<Profile> {
        let mut p = self.profile(id)?;
        p.name = name.map(str::to_owned).unwrap_or_else(|| format!("{} (copy)", p.name));
        p.id = String::new();
        p.created = 0;
        p.last_launched = 0;
        self.save_profile(&p)
    }

    /// `{"facet_profiles": 1, "profiles": [...]}` of the given profiles (all
    /// if empty).
    pub fn export_profiles(&self, ids: &[String]) -> Result<Value> {
        let all = self.profiles()?;
        let sel: Vec<&Profile> = all.iter().filter(|p| ids.is_empty() || ids.contains(&p.id)).collect();
        Ok(json!({"facet_profiles": 1, "profiles": sel}))
    }

    /// Imports an export, a list of profiles, one profile, or a bare
    /// fingerprint (`{"env", "prefs"}` from `facet-fingerprint`). Profiles
    /// whose id exists get a new id.
    pub fn import(&self, v: &Value, name: &str) -> Result<Vec<Profile>> {
        let items: Vec<Value> = if let Some(a) = v.get("profiles").and_then(|p| p.as_array()) {
            a.clone()
        } else if let Some(a) = v.as_array() {
            a.clone()
        } else {
            vec![v.clone()]
        };
        let mut out = Vec::new();
        for item in items {
            let mut p: Profile = if item.get("fingerprint").is_some() {
                serde_json::from_value(item)?
            } else {
                Profile {
                    name: if name.is_empty() { "Imported".into() } else { name.to_string() },
                    fingerprint: Fingerprint::from_json(&item)?,
                    ..Default::default()
                }
            };
            Fingerprint::from_json(&serde_json::to_value(&p.fingerprint)?)?;
            if p.proxy.is_empty() {
                p.proxy = p.fingerprint.proxy().unwrap_or_default();
            }
            if !valid_id(&p.id) || p.id == "default" || self.profile_path(&p.id)?.exists() {
                p.id = String::new();
            }
            out.push(self.save_profile(&p)?);
        }
        Ok(out)
    }

    // Browser data copies: `data/ID.tar.zst` (and `ID.prev.tar.zst`, the
    // one before) with `data/ID.json`.

    fn data_file(&self, id: &str, suffix: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            return Err(Error::Invalid(format!("bad profile id {id:?}")));
        }
        Ok(self.dir.join("data").join(format!("{id}{suffix}")))
    }

    /// The archive of the local copy of a profile's browser data.
    pub fn data_path(&self, id: &str) -> Result<PathBuf> {
        self.data_file(id, ".tar.zst")
    }

    /// Where a new copy is downloaded before [`Store::save_data`].
    pub fn data_temp_path(&self, id: &str) -> Result<PathBuf> {
        self.data_file(id, ".part")
    }

    /// The local copy of a profile's browser data, if any.
    pub fn data(&self, id: &str) -> Result<Option<DataSnapshot>> {
        let meta = self.data_file(id, ".json")?;
        if !self.data_path(id)?.exists() {
            return Ok(None);
        }
        match std::fs::read_to_string(meta) {
            Ok(s) => Ok(Some(serde_json::from_str(&s)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Makes the downloaded [`Store::data_temp_path`] the current copy (the
    /// current one becomes the previous).
    pub fn save_data(&self, id: &str, mut snap: DataSnapshot) -> Result<DataSnapshot> {
        let _g = self.lock.lock().unwrap();
        let (cur, prev, tmp) = (self.data_path(id)?, self.data_file(id, ".prev.tar.zst")?, self.data_temp_path(id)?);
        let old = std::fs::read_to_string(self.data_file(id, ".json")?).ok().and_then(|s| serde_json::from_str::<DataSnapshot>(&s).ok());
        if cur.exists() {
            std::fs::rename(&cur, &prev)?;
            snap.previous = old.map(|o| o.time);
        }
        std::fs::rename(&tmp, &cur)?;
        write_atomic(&self.data_file(id, ".json")?, serde_json::to_string_pretty(&snap)?.as_bytes())?;
        Ok(snap)
    }

    /// Copies the local copy of a profile's browser data to a file.
    pub fn export_data(&self, id: &str, dest: &Path) -> Result<DataSnapshot> {
        let snap = self.data(id)?.ok_or_else(|| Error::NotFound("this profile has no browser data copy on this computer; sync it first".into()))?;
        std::fs::copy(self.data_path(id)?, dest)?;
        Ok(snap)
    }

    /// Makes a file exported by [`Store::export_data`] the local copy of a
    /// profile's browser data.
    pub fn import_data(&self, id: &str, src: &Path) -> Result<DataSnapshot> {
        self.profile(id)?;
        let mut magic = [0u8; 4];
        std::io::Read::read_exact(&mut std::fs::File::open(src)?, &mut magic)
            .map_err(|_| Error::Invalid("not a Facet browser data file".into()))?;
        if magic != [0x28, 0xb5, 0x2f, 0xfd] {
            return Err(Error::Invalid("not a Facet browser data file".into()));
        }
        let tmp = self.data_temp_path(id)?;
        std::fs::copy(src, &tmp)?;
        let (size, sha256) = match crate::control::hash_file(&tmp) {
            Ok(x) => x,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.save_data(id, DataSnapshot { time: now_ms(), size, sha256, files: 0, server: String::new(), server_name: format!("文件 {name}"), took_ms: 0, previous: None })
    }

    /// Removes the local copies of a profile's browser data.
    pub fn delete_data(&self, id: &str) -> Result<()> {
        for suffix in [".tar.zst", ".prev.tar.zst", ".json", ".part"] {
            match std::fs::remove_file(self.data_file(id, suffix)?) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    // Settings.

    pub fn settings(&self) -> Result<Settings> {
        let _g = self.lock.lock().unwrap();
        self.read_json("settings.json")
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        let _g = self.lock.lock().unwrap();
        write_atomic(&self.dir.join("settings.json"), serde_json::to_string_pretty(s)?.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp() -> Fingerprint {
        let mut f = Fingerprint::default();
        f.set_config(&json!({"navigator.userAgent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:135.0)"}));
        f
    }

    #[test]
    fn crud() {
        let dir = std::env::temp_dir().join(format!("facet-sdk-test-{}", new_id()));
        let st = Store::open(&dir).unwrap();
        let cert = "ab".repeat(32);
        let s = st.add_server("", &format!("facet://tok@1.2.3.4:7000?cert={cert}")).unwrap();
        assert_eq!(s.name, "1.2.3.4:7000");
        assert_eq!(st.add_server("again", &s.link).unwrap().id, s.id);
        assert!(st.add_server("x", "facet://bad").is_err());

        let p = st.save_profile(&Profile { name: "A".into(), fingerprint: fp(), ..Default::default() }).unwrap();
        assert_eq!(p.summary().os, "macos");
        let c = st.clone_profile(&p.id, None).unwrap();
        assert_ne!(c.id, p.id);
        assert_eq!(st.profiles().unwrap().len(), 2);
        let export = st.export_profiles(&[p.id.clone()]).unwrap();
        let imported = st.import(&export, "").unwrap();
        assert_eq!(imported.len(), 1);
        assert_ne!(imported[0].id, p.id);
        let bare = st.import(&serde_json::to_value(fp()).unwrap(), "bare").unwrap();
        assert_eq!(bare[0].name, "bare");
        st.delete_profile(&p.id).unwrap();
        assert!(matches!(st.profile(&p.id), Err(Error::NotFound(_))));
        assert!(st.profile("../x").is_err());
        let mut set = st.settings().unwrap();
        assert!(set.viewer.audio);
        set.viewer.audio = false;
        st.save_settings(&set).unwrap();
        assert!(!st.settings().unwrap().viewer.audio);
        let _ = std::fs::remove_dir_all(dir);
    }
}
