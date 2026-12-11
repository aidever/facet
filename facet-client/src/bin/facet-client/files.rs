/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Files: downloads finished in the browser arrive as `KIND_FILE` frames and
//! are saved to the local Downloads folder; files picked for an upload
//! (`<input type=file>`) are sent to the server in chunks.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use facet_proto::{FILE_BEGIN, FILE_DATA, FILE_END};
use serde_json::json;

use crate::diag::log;
use crate::net::Outbox;

const UPLOAD_CHUNK: usize = 192 << 10;

fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = base.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "download".into() } else { s }
}

/// `dir/name`, or `dir/stem (2).ext` etc. if that exists.
fn unique(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (2..)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

struct Incoming {
    part: PathBuf,
    file: File,
    name: String,
    total: u64,
    received: u64,
    last_report: std::time::Instant,
}

/// Progress or completion event from streaming downloads.
pub enum DownloadEvent {
    Progress { name: String, received: u64, total: u64 },
    Done(PathBuf),
}

/// Downloads being received on one connection. Unfinished ones are removed
/// when the connection ends.
#[derive(Default)]
pub struct Downloads {
    active: HashMap<u32, Incoming>,
}

impl Downloads {
    fn dir() -> PathBuf {
        dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(std::env::temp_dir)
    }

    /// Handles one frame; returns progress updates or the saved path when complete.
    pub fn handle(&mut self, payload: &[u8]) -> Option<DownloadEvent> {
        if payload.len() < 5 {
            return None;
        }
        let id = u32::from_le_bytes(payload[..4].try_into().unwrap());
        let data = &payload[5..];
        match payload[4] {
            FILE_BEGIN => {
                let v: serde_json::Value = serde_json::from_slice(data).unwrap_or_default();
                let name = safe_name(v["name"].as_str().unwrap_or("download"));
                let total = v["size"].as_u64().unwrap_or(0);
                let dir = Self::dir();
                let part = unique(&dir, &format!("{name}.part"));
                match std::fs::create_dir_all(&dir).and_then(|_| File::create(&part)) {
                    Ok(file) => {
                        log(&format!("download: receiving {name} ({total} bytes)"));
                        self.active.insert(
                            id,
                            Incoming {
                                part,
                                file,
                                name: name.clone(),
                                total,
                                received: 0,
                                last_report: std::time::Instant::now(),
                            },
                        );
                        return Some(DownloadEvent::Progress { name, received: 0, total });
                    }
                    Err(e) => log(&format!("download: cannot write {}: {e}", part.display())),
                }
            }
            FILE_DATA => {
                if let Some(d) = self.active.get_mut(&id) {
                    if let Err(e) = d.file.write_all(data) {
                        log(&format!("download {}: {e}", d.name));
                        let d = self.active.remove(&id).unwrap();
                        let _ = std::fs::remove_file(d.part);
                    } else {
                        d.received += data.len() as u64;
                        if d.last_report.elapsed() >= std::time::Duration::from_millis(400) {
                            d.last_report = std::time::Instant::now();
                            return Some(DownloadEvent::Progress {
                                name: d.name.clone(),
                                received: d.received,
                                total: d.total,
                            });
                        }
                    }
                }
            }
            FILE_END => {
                let d = self.active.remove(&id)?;
                drop(d.file);
                let dest = unique(d.part.parent()?, &d.name);
                return match std::fs::rename(&d.part, &dest) {
                    Ok(()) => {
                        log(&format!("download saved: {}", dest.display()));
                        Some(DownloadEvent::Done(dest))
                    }
                    Err(e) => {
                        log(&format!("download {}: {e}", d.name));
                        None
                    }
                };
            }
            _ => {}
        }
        None
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        for (_, d) in self.active.drain() {
            drop(d.file);
            let _ = std::fs::remove_file(d.part);
        }
    }
}

/// Answers the browser's file picker: shows a file dialog, then sends the
/// chosen files (or a cancel). Runs on its own thread.
pub fn pick_and_upload(outbox: Arc<Outbox>, req: serde_json::Value) {
    let id = req["id"].clone();
    let mut dialog = rfd::AsyncFileDialog::new();
    if let Some(t) = req["title"].as_str().filter(|t| !t.is_empty()) {
        dialog = dialog.set_title(t);
    }
    if let Some(dir) = dirs::document_dir().or_else(dirs::home_dir) {
        dialog = dialog.set_directory(dir);
    }
    for f in req["filters"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        // Only "*.ext" patterns map to dialog filters; "*" and "*.*" mean
        // anything, which the dialog allows anyway.
        let exts: Vec<String> = f["patterns"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| p.as_str()?.strip_prefix("*.").map(str::to_owned))
            .filter(|e| !e.is_empty() && e != "*")
            .collect();
        if !exts.is_empty() {
            dialog = dialog.add_filter(f["name"].as_str().unwrap_or("Files"), &exts);
        }
    }
    let picked: Vec<PathBuf> = if req["multiple"].as_bool().unwrap_or(false) {
        pollster::block_on(dialog.pick_files()).unwrap_or_default().iter().map(|h| h.path().to_path_buf()).collect()
    } else {
        pollster::block_on(dialog.pick_file()).map(|h| h.path().to_path_buf()).into_iter().collect()
    };
    if picked.is_empty() {
        log("upload: file dialog cancelled");
        outbox.send(&json!({"t": "upload-cancel", "id": id}));
        return;
    }
    upload_batch(&outbox, id, &picked, None);
}

/// Uploads files dragged & dropped from the local desktop onto the window,
/// instructing the browser to synthesize a drop event at `(x, y)` CSS pixels.
pub fn upload_dropped(outbox: Arc<Outbox>, paths: Vec<PathBuf>, x: f64, y: f64) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_DROP_ID: AtomicU64 = AtomicU64::new(0x8000_0000);
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if paths.is_empty() {
        return;
    }
    let id = json!(NEXT_DROP_ID.fetch_add(1, Ordering::Relaxed));
    upload_batch(&outbox, id, &paths, Some((x, y)));
}

fn upload_batch(outbox: &Outbox, id: serde_json::Value, picked: &[PathBuf], drop: Option<(f64, f64)>) {
    let files: Vec<_> = picked
        .iter()
        .map(|p| {
            json!({
                "name": p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                "size": std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            })
        })
        .collect();
    log(&format!("upload: {} file(s){}", picked.len(), if drop.is_some() { " (drag-drop)" } else { "" }));
    let mut begin = json!({"t": "upload-begin", "id": id, "files": files});
    if let Some((x, y)) = drop {
        begin["drop"] = json!({"x": x, "y": y});
    }
    if !outbox.send(&begin) {
        return;
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut buf = vec![0u8; UPLOAD_CHUNK];
    for (i, path) in picked.iter().enumerate() {
        let mut f = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                log(&format!("upload: {}: {e}", path.display()));
                continue;
            }
        };
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if !outbox.send(&json!({"t": "upload", "id": id, "i": i, "d": b64.encode(&buf[..n])})) {
                        log("upload: connection lost");
                        return;
                    }
                }
                Err(e) => {
                    log(&format!("upload: {}: {e}", path.display()));
                    break;
                }
            }
        }
    }
    outbox.send(&json!({"t": "upload-end", "id": id}));
}

#[cfg(test)]
mod tests {
    #[test]
    fn unique_names() {
        let dir = std::env::temp_dir().join(format!("facet-unique-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(super::unique(&dir, "a.txt"), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), "").unwrap();
        assert_eq!(super::unique(&dir, "a.txt"), dir.join("a (2).txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
