/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Persistent disk cache of WebP images keyed by 16-byte truncated SHA-256 so
//! reconnects and repeat sessions skip cross-border image downloads.

use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

/// Least recently used cached WebP files are pruned beyond this (256 MiB).
const MAX_BYTES: u64 = 256 << 20;
/// Maximum number of image hashes advertised in the view hello.
const MAX_LISTED: usize = 512;

pub struct DiskImageCache {
    dir: Option<PathBuf>,
    writer: Option<SyncSender<([u8; 16], Vec<u8>)>>,
}

fn hex16(h: &[u8; 16]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

impl DiskImageCache {
    pub fn open() -> Self {
        let dir = dirs::cache_dir().map(|d| d.join("facet").join("images"));
        let dir = dir.filter(|d| std::fs::create_dir_all(d).is_ok());
        let writer = dir.as_ref().map(|d| {
            let dir_bg = d.clone();
            let (tx, rx) = mpsc::sync_channel::<([u8; 16], Vec<u8>)>(128);
            let _ = thread::Builder::new().name("img-disk-wr".into()).spawn(move || {
                while let Ok((hash, webp)) = rx.recv() {
                    let name = hex16(&hash);
                    let dst = dir_bg.join(&name);
                    if dst.exists() {
                        continue;
                    }
                    let tmp = dir_bg.join(format!("{name}.tmp"));
                    if std::fs::write(&tmp, &webp).and_then(|_| std::fs::rename(&tmp, &dst)).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            });
            tx
        });
        let cache = DiskImageCache { dir, writer };
        cache.prune();
        cache
    }

    fn files(&self) -> Vec<(String, u64, SystemTime)> {
        let Some(dir) = &self.dir else { return Vec::new() };
        let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut v: Vec<_> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let m = e.metadata().ok()?;
                (name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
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

    /// Up to `MAX_LISTED` most recently used 32-char hex hashes for the view hello.
    pub fn listed(&self) -> Vec<String> {
        self.files().into_iter().take(MAX_LISTED).map(|f| f.0).collect()
    }

    /// Persists raw WebP bytes asynchronously (never blocks the network thread).
    pub fn store_async(&self, hash: [u8; 16], webp: Vec<u8>) {
        if let Some(w) = &self.writer {
            let _ = w.try_send((hash, webp));
        }
    }

    /// Reads and hash-verifies a cached WebP blob from disk.
    pub fn get(&self, hash: &[u8; 16]) -> Option<Vec<u8>> {
        let path = self.dir.as_ref()?.join(hex16(hash));
        let data = std::fs::read(&path).ok()?;
        let digest = Sha256::digest(&data);
        if &digest[..16] != hash {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        if let Ok(f) = std::fs::File::options().append(true).open(&path) {
            let _ = f.set_modified(SystemTime::now());
        }
        Some(data)
    }
}
