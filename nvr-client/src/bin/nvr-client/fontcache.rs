/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Font files from the server, kept on disk by SHA-256 so that a reconnect
//! does not download them again (the browser's CJK fonts alone are ~35 MB).
//! The view hello lists what is here; the server sends only the rest.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::diag::log;

/// Least recently used files go beyond this.
const MAX_BYTES: u64 = 1 << 30;
/// At most this many hashes go into the hello.
const MAX_LISTED: usize = 600;

pub struct FontCache {
    dir: Option<PathBuf>,
    mem: HashMap<[u8; 32], Arc<Vec<u8>>>,
}

fn hex(h: &[u8; 32]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

impl FontCache {
    pub fn open() -> FontCache {
        let dir = dirs::cache_dir().map(|d| d.join("nvr-browser").join("fonts"));
        let dir = dir.filter(|d| std::fs::create_dir_all(d).is_ok());
        let cache = FontCache { dir, mem: HashMap::new() };
        cache.prune();
        cache
    }

    /// Cached files, most recently used first.
    fn files(&self) -> Vec<(String, u64, SystemTime)> {
        let Some(dir) = &self.dir else { return Vec::new() };
        let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut v: Vec<_> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let m = e.metadata().ok()?;
                (name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
                    .then(|| (name, m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
            })
            .collect();
        v.sort_by(|a, b| b.2.cmp(&a.2));
        v
    }

    fn prune(&self) {
        let Some(dir) = &self.dir else { return };
        let mut total = 0;
        for (name, len, _) in self.files() {
            total += len;
            if total > MAX_BYTES {
                let _ = std::fs::remove_file(dir.join(name));
            }
        }
    }

    /// For the view hello.
    pub fn listed(&self) -> Vec<String> {
        self.files().into_iter().take(MAX_LISTED).map(|f| f.0).collect()
    }

    pub fn store(&mut self, hash: [u8; 32], data: Vec<u8>) {
        if <[u8; 32]>::from(Sha256::digest(&data)) != hash {
            log("font file from the server does not match its hash; ignored");
            return;
        }
        if let Some(dir) = &self.dir {
            let tmp = dir.join(format!("{}.tmp", hex(&hash)));
            if std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, dir.join(hex(&hash)))).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        self.mem.insert(hash, Arc::new(data));
    }

    pub fn get(&mut self, hash: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
        if let Some(d) = self.mem.get(hash) {
            return Some(d.clone());
        }
        let path = self.dir.as_ref()?.join(hex(hash));
        let data = std::fs::read(&path).ok()?;
        if <[u8; 32]>::from(Sha256::digest(&data)) != *hash {
            log("cached font file is damaged; removed (reconnect to fetch it again)");
            let _ = std::fs::remove_file(&path);
            return None;
        }
        // Mark as used, for pruning.
        if let Ok(f) = std::fs::File::options().append(true).open(&path) {
            let _ = f.set_modified(SystemTime::now());
        }
        let data = Arc::new(data);
        self.mem.insert(*hash, data.clone());
        Some(data)
    }
}
