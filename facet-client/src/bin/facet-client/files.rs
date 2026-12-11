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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use facet_proto::{FILE_BEGIN, FILE_DATA, FILE_END};
use serde_json::json;

use crate::diag::log;
use crate::net::Outbox;

const UPLOAD_CHUNK: usize = 192 << 10;
const MAX_FOLDER_FILES: usize = 500;
const MAX_FOLDER_BYTES: u64 = 512 << 20;

/// Remembers the directory of the last picked file so subsequent file dialogs
/// open directly where the user was working instead of resetting to Documents.
static LAST_PICK_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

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
    started: Instant,
    last_report: Instant,
}

/// Progress or completion event from streaming downloads.
pub enum DownloadEvent {
    Progress { name: String, received: u64, total: u64, bps: u64 },
    Done { path: PathBuf, size: u64 },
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

    /// Resolves a downloaded filename to its local path in Downloads, falling
    /// back to the Downloads directory itself if the exact file is not found.
    pub fn find_downloaded(name: &str) -> PathBuf {
        let dir = Self::dir();
        let candidate = dir.join(safe_name(name));
        if candidate.exists() { candidate } else { dir }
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
                        let now = Instant::now();
                        self.active.insert(
                            id,
                            Incoming {
                                part,
                                file,
                                name: name.clone(),
                                total,
                                received: 0,
                                started: now,
                                last_report: now,
                            },
                        );
                        return Some(DownloadEvent::Progress { name, received: 0, total, bps: 0 });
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
                        if d.last_report.elapsed() >= Duration::from_millis(350) {
                            d.last_report = Instant::now();
                            let secs = d.started.elapsed().as_secs_f64().max(0.05);
                            let bps = (d.received as f64 / secs) as u64;
                            return Some(DownloadEvent::Progress {
                                name: d.name.clone(),
                                received: d.received,
                                total: d.total,
                                bps,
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
                        let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(d.received);
                        log(&format!("download saved: {} ({size} bytes)", dest.display()));
                        Some(DownloadEvent::Done { path: dest, size })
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

/// Answers the browser's file picker: shows a native file/folder dialog
/// (remembering the last visited folder), then streams chosen files with
/// progress callbacks. Runs on its own thread.
pub fn pick_and_upload(
    outbox: Arc<Outbox>,
    req: serde_json::Value,
    #[cfg_attr(not(windows), allow(unused_variables))] window: Option<Arc<winit::window::Window>>,
    on_progress: impl Fn(usize, u64, u64),
) {
    let id = req["id"].clone();
    let mut dialog = rfd::AsyncFileDialog::new();
    #[cfg(windows)]
    if let Some(w) = &window {
        dialog = dialog.set_parent(w.as_ref());
    }
    if let Some(t) = req["title"].as_str().filter(|t| !t.is_empty()) {
        dialog = dialog.set_title(t);
    }
    let start_dir = LAST_PICK_DIR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .filter(|d| d.is_dir())
        .or_else(|| dirs::document_dir().or_else(dirs::home_dir));
    if let Some(dir) = start_dir {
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
    let picked: Vec<PathBuf> = if req["folder"].as_bool().unwrap_or(false) {
        if let Some(dir) = pollster::block_on(dialog.pick_folder()).map(|h| h.path().to_path_buf()) {
            *LAST_PICK_DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
            collect_folder_files(&dir)
        } else {
            Vec::new()
        }
    } else if req["multiple"].as_bool().unwrap_or(false) {
        pollster::block_on(dialog.pick_files()).unwrap_or_default().iter().map(|h| h.path().to_path_buf()).collect()
    } else {
        pollster::block_on(dialog.pick_file()).map(|h| h.path().to_path_buf()).into_iter().collect()
    };
    if let Some(parent) = picked.first().and_then(|p| p.parent()) {
        *LAST_PICK_DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(parent.to_path_buf());
    }
    if picked.is_empty() {
        log("upload: file dialog cancelled");
        outbox.send(&json!({"t": "upload-cancel", "id": id}));
        return;
    }
    upload_batch(&outbox, id, &picked, None, on_progress);
}

fn collect_folder_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut total_bytes = 0u64;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 || out.len() >= MAX_FOLDER_FILES {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push((p, depth + 1));
            } else if meta.is_file() {
                let len = meta.len();
                if total_bytes + len > MAX_FOLDER_BYTES || out.len() >= MAX_FOLDER_FILES {
                    continue;
                }
                total_bytes += len;
                out.push(p);
            }
        }
    }
    out
}

/// Uploads files dragged & dropped from the local desktop onto the window,
/// instructing the browser to synthesize a drop event at `(x, y)` CSS pixels.
pub fn upload_dropped(outbox: Arc<Outbox>, paths: Vec<PathBuf>, x: f64, y: f64, on_progress: impl Fn(usize, u64, u64)) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_DROP_ID: AtomicU64 = AtomicU64::new(0x8000_0000);
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if paths.is_empty() {
        return;
    }
    let id = json!(NEXT_DROP_ID.fetch_add(1, Ordering::Relaxed));
    upload_batch(&outbox, id, &paths, Some((x, y)), on_progress);
}

fn upload_batch(
    outbox: &Outbox,
    id: serde_json::Value,
    picked: &[PathBuf],
    drop: Option<(f64, f64)>,
    on_progress: impl Fn(usize, u64, u64),
) {
    let mut total_bytes = 0u64;
    let files: Vec<_> = picked
        .iter()
        .map(|p| {
            let sz = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            total_bytes += sz;
            json!({
                "name": p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                "size": sz,
            })
        })
        .collect();
    log(&format!("upload: {} file(s) ({total_bytes} bytes){}", picked.len(), if drop.is_some() { " (drag-drop)" } else { "" }));
    let mut begin = json!({"t": "upload-begin", "id": id, "files": files});
    if let Some((x, y)) = drop {
        begin["drop"] = json!({"x": x, "y": y});
    }
    if !outbox.send(&begin) {
        return;
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut buf = vec![0u8; UPLOAD_CHUNK];
    let mut sent = 0u64;
    let mut last_report = Instant::now();
    if total_bytes >= (256 << 10) {
        on_progress(picked.len(), 0, total_bytes);
    }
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
                    sent += n as u64;
                    if total_bytes >= (256 << 10) && last_report.elapsed() >= Duration::from_millis(250) {
                        last_report = Instant::now();
                        on_progress(picked.len(), sent, total_bytes);
                    }
                }
                Err(e) => {
                    log(&format!("upload: {}: {e}", path.display()));
                    break;
                }
            }
        }
    }
    if total_bytes >= (256 << 10) {
        on_progress(picked.len(), total_bytes, total_bytes);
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
