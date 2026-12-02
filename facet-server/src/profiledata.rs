/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! A profile's browser data (cookies, logins, site storage, history, open
//! tabs, permissions) as one archive (tar, zstd), so that clients can keep
//! a copy and bring a profile to another server.
//!
//! Archives go over the control connection in chunks:
//!
//! - `data_export {profile}` makes a snapshot, also of a running browser
//!   (SQLite databases are copied with their write-ahead log, again until
//!   no write came in between), and answers `{xfer, size, sha256, files}`;
//!   `data_read {xfer, offset, len}` answers `{data}` (base64);
//!   `data_done {xfer}` drops it.
//! - `data_import {profile, size, sha256}` answers `{xfer}`;
//!   `data_write {xfer, offset, data}` (any order, several at once);
//!   `data_commit {xfer}` checks the archive and replaces the profile's
//!   data with it (its browser is stopped meanwhile and started again).
//!
//! Caches and anything the browser makes again are left out.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::browsers::Browsers;
use crate::profile;

/// Largest chunk of `data_read` / `data_write` (base64 of it stays well
/// under the control line limit).
pub const MAX_CHUNK: usize = 1 << 20;
/// Largest archive accepted.
const MAX_ARCHIVE: u64 = 8 << 30;
/// Unused transfers are dropped after this.
const IDLE: Duration = Duration::from_secs(15 * 60);

/// Top-level entries (or paths below the profile) left out.
const SKIP: &[&str] = &[
    "cache2",
    "startupCache",
    "thumbnails",
    "crashes",
    "minidumps",
    "datareporting",
    "saved-telemetry-pings",
    "shader-cache",
    "safebrowsing",
    "safebrowsing-updating",
    "OfflineCache",
    "jumpListCache",
    "storage/temporary",
    "storage/to-be-removed",
    "lock",
    ".parentlock",
    "parent.lock",
    // Written by the server at every start.
    "user.js",
    "Telemetry.ShutdownTime.txt",
];

fn skipped(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    SKIP.contains(&rel)
        || name.ends_with("-shm")
        || name.ends_with(".tmp")
        || name.ends_with("-journal")
        || rel.starts_with("gmp")
}

enum Kind {
    Export,
    Import { profile: String, size: u64, sha256: String },
}

struct Xfer {
    path: PathBuf,
    kind: Kind,
    touched: Instant,
}

pub struct Transfers {
    dir: PathBuf,
    map: Mutex<HashMap<String, Xfer>>,
}

impl Transfers {
    /// Transfers in `dir` (emptied: transfers do not outlive the server).
    pub fn new(dir: PathBuf) -> Transfers {
        let _ = std::fs::remove_dir_all(&dir);
        Transfers { dir, map: Mutex::new(HashMap::new()) }
    }

    fn sweep(&self) {
        self.map.lock().unwrap().retain(|_, x| {
            let keep = x.touched.elapsed() < IDLE;
            if !keep {
                let _ = std::fs::remove_file(&x.path);
            }
            keep
        });
    }

    fn add(&self, kind: Kind) -> Result<(String, PathBuf), String> {
        self.sweep();
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let mut r = [0u8; 12];
        File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut r)).map_err(|e| e.to_string())?;
        let id: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let path = self.dir.join(format!("{id}.tar.zst"));
        self.map.lock().unwrap().insert(id.clone(), Xfer { path: path.clone(), kind, touched: Instant::now() });
        Ok((id, path))
    }

    fn get(&self, id: &str) -> Result<(PathBuf, Option<(String, u64, String)>), String> {
        let mut m = self.map.lock().unwrap();
        let x = m.get_mut(id).ok_or("unknown or expired transfer")?;
        x.touched = Instant::now();
        let imp = match &x.kind {
            Kind::Export => None,
            Kind::Import { profile, size, sha256 } => Some((profile.clone(), *size, sha256.clone())),
        };
        Ok((x.path.clone(), imp))
    }

    fn remove(&self, id: &str) {
        if let Some(x) = self.map.lock().unwrap().remove(id) {
            let _ = std::fs::remove_file(&x.path);
        }
    }

    /// One of the `data_*` commands.
    pub fn handle(&self, bs: &Browsers, t: &str, req: &Value) -> Result<Value, String> {
        let b64 = base64::engine::general_purpose::STANDARD;
        let xfer = || req["xfer"].as_str().unwrap_or("");
        match t {
            "data_export" => {
                let id = profile_id(req)?;
                let dir = profile::profile_dir(&bs.state, &bs.default_cfg, id);
                if !dir.is_dir() {
                    return Err(format!("profile {id} has no browser data on this server"));
                }
                let (x, path) = self.add(Kind::Export)?;
                match snapshot(&dir, &path) {
                    Ok(files) => {
                        let (size, sha) = hash_file(&path).map_err(|e| e.to_string())?;
                        Ok(json!({"xfer": x, "size": size, "sha256": sha, "files": files}))
                    }
                    Err(e) => {
                        self.remove(&x);
                        Err(format!("snapshot of {id}: {e}"))
                    }
                }
            }
            "data_read" => {
                let (path, _) = self.get(xfer())?;
                let off = req["offset"].as_u64().unwrap_or(0);
                let len = (req["len"].as_u64().unwrap_or(MAX_CHUNK as u64) as usize).min(MAX_CHUNK);
                let f = File::open(&path).map_err(|e| e.to_string())?;
                let mut buf = vec![0u8; len];
                let mut n = 0;
                while n < len {
                    match f.read_at(&mut buf[n..], off + n as u64) {
                        Ok(0) => break,
                        Ok(k) => n += k,
                        Err(e) => return Err(e.to_string()),
                    }
                }
                buf.truncate(n);
                Ok(json!({"data": b64.encode(&buf), "len": n}))
            }
            "data_done" => {
                self.remove(xfer());
                Ok(json!({}))
            }
            "data_import" => {
                let id = profile_id(req)?.to_string();
                let size = req["size"].as_u64().ok_or("no size")?;
                if size > MAX_ARCHIVE {
                    return Err("archive too large".into());
                }
                let sha256 = req["sha256"].as_str().unwrap_or("").to_ascii_lowercase();
                if sha256.len() != 64 {
                    return Err("no sha256".into());
                }
                let (x, path) = self.add(Kind::Import { profile: id, size, sha256 })?;
                File::create(&path).and_then(|f| f.set_len(size)).map_err(|e| e.to_string())?;
                Ok(json!({"xfer": x, "chunk": MAX_CHUNK}))
            }
            "data_write" => {
                let (path, imp) = self.get(xfer())?;
                let (_, size, _) = imp.ok_or("not an import")?;
                let off = req["offset"].as_u64().ok_or("no offset")?;
                let data = b64.decode(req["data"].as_str().unwrap_or("")).map_err(|e| format!("bad data: {e}"))?;
                if off + data.len() as u64 > size {
                    return Err("write past the end of the archive".into());
                }
                let f = std::fs::OpenOptions::new().write(true).open(&path).map_err(|e| e.to_string())?;
                f.write_all_at(&data, off).map_err(|e| e.to_string())?;
                Ok(json!({}))
            }
            "data_commit" => {
                let x = xfer().to_string();
                let (path, imp) = self.get(&x)?;
                let (id, size, sha) = imp.ok_or("not an import")?;
                let result = (|| {
                    let (got_size, got_sha) = hash_file(&path).map_err(|e| e.to_string())?;
                    if got_size != size || got_sha != sha {
                        return Err("the archive arrived damaged (checksum mismatch); try again".to_string());
                    }
                    install(bs, &id, &path)
                })();
                self.remove(&x);
                result.map(|files| json!({"files": files}))
            }
            _ => Err(format!("unknown command {t:?}")),
        }
    }
}

fn profile_id(req: &Value) -> Result<&str, String> {
    let id = req["profile"].as_str().unwrap_or("");
    if profile::valid_id(id) || id == profile::DEFAULT_ID {
        Ok(id)
    } else {
        Err(format!("bad profile id {id:?}"))
    }
}

fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 << 10];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((n, h.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

fn stamp(p: &Path) -> Option<(u64, SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Reads a file; a SQLite database together with its write-ahead log,
/// again until neither changed while being read.
fn read_consistent(path: &Path) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let wal = path.with_file_name(format!("{name}-wal"));
    if !wal.exists() {
        return Ok(vec![(name, std::fs::read(path)?)]);
    }
    let wal_name = format!("{name}-wal");
    let mut last = None;
    for _ in 0..20 {
        let before = (stamp(path), stamp(&wal));
        let db = std::fs::read(path)?;
        let log = std::fs::read(&wal).unwrap_or_default();
        let after = (stamp(path), stamp(&wal));
        let pair = vec![(name.clone(), db), (wal_name.clone(), log)];
        if before == after {
            return Ok(pair);
        }
        last = Some(pair);
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(last.unwrap())
}

/// Writes the archive of profile directory `dir` to `out`; answers the
/// number of files.
fn snapshot(dir: &Path, out: &Path) -> std::io::Result<u64> {
    let f = File::create(out)?;
    let enc = zstd::Encoder::new(f, 6)?;
    let mut tar = tar::Builder::new(enc);
    tar.mode(tar::HeaderMode::Deterministic);
    let mut files = 0;
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, rel)) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&path)?.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Some(name) = e.file_name().to_str().map(str::to_owned) else { continue };
            let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if skipped(&r) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push((e.path(), r));
            } else if ft.is_file() {
                // The log goes with its database.
                if name.ends_with("-wal") && e.path().with_file_name(name.trim_end_matches("-wal")).exists() {
                    continue;
                }
                let parts = match read_consistent(&e.path()) {
                    Ok(p) => p,
                    // Gone meanwhile (the browser removes files as it runs).
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(std::io::Error::new(err.kind(), format!("{r}: {err}"))),
                };
                for (n, data) in parts {
                    let p = if rel.is_empty() { n } else { format!("{rel}/{n}") };
                    let mut h = tar::Header::new_gnu();
                    h.set_size(data.len() as u64);
                    h.set_mode(0o600);
                    h.set_entry_type(tar::EntryType::Regular);
                    tar.append_data(&mut h, &p, data.as_slice())?;
                    files += 1;
                }
            }
        }
    }
    tar.into_inner()?.finish()?.sync_all()?;
    Ok(files)
}

/// Replaces profile `id`'s data with the archive at `path`: its browser
/// (if any) is stopped meanwhile and started again after.
fn install(bs: &Browsers, id: &str, path: &Path) -> Result<u64, String> {
    let dir = profile::profile_dir(&bs.state, &bs.default_cfg, id);
    let parent = dir.parent().ok_or("bad profile dir")?.to_path_buf();
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(".{}.import", dir.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let unpacked = (|| -> std::io::Result<u64> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(0))?;
        let mut ar = tar::Archive::new(zstd::Decoder::new(f)?);
        let mut n = 0;
        for e in ar.entries()? {
            let mut e = e?;
            if !matches!(e.header().entry_type(), tar::EntryType::Regular | tar::EntryType::Directory) {
                continue;
            }
            // unpack_in refuses paths leaving the directory.
            if e.unpack_in(&tmp)? && e.header().entry_type() == tar::EntryType::Regular {
                n += 1;
            }
        }
        Ok(n)
    })();
    let files = match unpacked {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("unpacking: {e}"));
        }
    };

    // Stop its browser while the data changes.
    let browser = bs.get(Some(id));
    let was_running = browser.as_ref().is_some_and(|b| !b.paused());
    if let Some(b) = browser.as_ref().filter(|_| was_running) {
        b.pause();
        let start = Instant::now();
        while b.pid().is_some() && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if b.pid().is_some() {
            b.resume();
            let _ = std::fs::remove_dir_all(&tmp);
            return Err("the profile's browser did not stop; try again".into());
        }
    }
    let old = parent.join(format!(".{}.old", dir.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_dir_all(&old);
    let swapped = (|| -> std::io::Result<()> {
        if dir.exists() {
            std::fs::rename(&dir, &old)?;
        }
        if let Err(e) = std::fs::rename(&tmp, &dir) {
            let _ = std::fs::rename(&old, &dir);
            return Err(e);
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_dir_all(&tmp);
    if was_running {
        browser.unwrap().resume();
    }
    swapped.map_err(|e| format!("replacing the profile: {e}"))?;
    eprintln!("facet-server: browser data of profile {id} restored ({files} files)");
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips() {
        assert!(skipped("cache2"));
        assert!(skipped("storage/temporary"));
        assert!(skipped("cookies.sqlite-shm"));
        assert!(skipped("gmp-gmpopenh264"));
        assert!(!skipped("cookies.sqlite"));
        assert!(!skipped("storage/default"));
        assert!(!skipped("sessionstore-backups"));
    }

    #[test]
    fn round_trip() {
        let base = std::env::temp_dir().join(format!("facet-pd-{}", std::process::id()));
        let src = base.join("src");
        std::fs::create_dir_all(src.join("storage/default/https+++a.example/ls")).unwrap();
        std::fs::create_dir_all(src.join("cache2/entries")).unwrap();
        std::fs::write(src.join("cookies.sqlite"), b"db").unwrap();
        std::fs::write(src.join("cookies.sqlite-wal"), b"wal").unwrap();
        std::fs::write(src.join("cookies.sqlite-shm"), b"shm").unwrap();
        std::fs::write(src.join("storage/default/https+++a.example/ls/data.sqlite"), b"ls").unwrap();
        std::fs::write(src.join("cache2/entries/x"), b"cache").unwrap();
        std::fs::write(src.join("lock"), b"").unwrap();
        let ar = base.join("a.tar.zst");
        assert_eq!(snapshot(&src, &ar).unwrap(), 3);
        let out = base.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let mut a = tar::Archive::new(zstd::Decoder::new(File::open(&ar).unwrap()).unwrap());
        a.unpack(&out).unwrap();
        assert_eq!(std::fs::read(out.join("cookies.sqlite-wal")).unwrap(), b"wal");
        assert_eq!(std::fs::read(out.join("storage/default/https+++a.example/ls/data.sqlite")).unwrap(), b"ls");
        assert!(!out.join("cache2").exists());
        assert!(!out.join("cookies.sqlite-shm").exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
