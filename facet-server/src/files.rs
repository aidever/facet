/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Files between the browser and the client: finished downloads are sent to
//! the connected clients; files a client picks for an upload are written
//! where the browser's file picker can hand them to the page.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use facet_proto::{frame, FILE_BEGIN, FILE_DATA, FILE_END, KIND_FILE};

use crate::browser::Browser;
use crate::hub::Shared;

/// Small file chunks keep download writes preemptible by interactive pictures.
const CHUNK: usize = 64 << 10;
/// Maximum buffered download chunks per viewer before the reader pauses.
const FILE_QUEUE_MAX: usize = 4;

static NEXT_DOWNLOAD: AtomicU32 = AtomicU32::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Active,
    Done,
    Canceled,
}

struct StreamControl {
    state: Mutex<(StreamState, PathBuf)>,
    wake: Condvar,
}

/// Coordinates active streaming downloads per browser instance so large files
/// are forwarded to clients as the browser writes them instead of waiting for
/// the download to finish first.
#[derive(Default)]
pub struct StreamDownloads {
    active: Mutex<HashMap<u64, Arc<StreamControl>>>,
}

impl StreamDownloads {
    pub fn start(&self, shared: Arc<Shared>, dir: PathBuf, browser_id: u64, path: &str, part: &str, size: u64) {
        let Ok(dir_canon) = dir.canonicalize() else { return };
        let target = PathBuf::from(path);
        // Validate that the target file sits inside the browser's download directory.
        let Some(parent) = target.parent().and_then(|p| p.canonicalize().ok()) else { return };
        if !parent.starts_with(&dir_canon) {
            eprintln!("facet-server: refusing to stream {} (outside download directory)", target.display());
            return;
        }
        let part_path = if !part.is_empty() {
            let p = PathBuf::from(part);
            if p.parent().and_then(|d| d.canonicalize().ok()).is_some_and(|d| d.starts_with(&dir_canon)) {
                Some(p)
            } else {
                None
            }
        } else {
            None
        };
        let ctrl = Arc::new(StreamControl {
            state: Mutex::new((StreamState::Active, target.clone())),
            wake: Condvar::new(),
        });
        self.active.lock().unwrap_or_else(|e| e.into_inner()).insert(browser_id, ctrl.clone());
        let name = safe_name(&target.file_name().unwrap_or_default().to_string_lossy());
        let id = NEXT_DOWNLOAD.fetch_add(1, Ordering::Relaxed);
        thread::spawn(move || {
            eprintln!("facet-server: streaming download {name} ({size} bytes)");
            let begin = serde_json::json!({"name": name, "size": size}).to_string();
            shared.broadcast_file(file_frame(id, FILE_BEGIN, begin.as_bytes()));
            let mut buf = vec![0u8; CHUNK];
            let mut offset = 0u64;
            let mut file: Option<File> = None;
            let mut opened_final = false;
            let started = Instant::now();
            loop {
                let (st, final_path) = {
                    let g = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                    (g.0, g.1.clone())
                };
                if st == StreamState::Canceled || shared.closed() {
                    break;
                }
                // Switch to the final path once the browser finishes and renames the .part file.
                if st == StreamState::Done && !opened_final {
                    if let Ok(mut f) = File::open(&final_path) {
                        if f.seek(SeekFrom::Start(offset)).is_ok() {
                            file = Some(f);
                            opened_final = true;
                        }
                    }
                } else if file.is_none() {
                    if let Some(p) = &part_path {
                        if let Ok(mut f) = File::open(p) {
                            let _ = f.seek(SeekFrom::Start(offset));
                            file = Some(f);
                        }
                    }
                    if file.is_none() {
                        if let Ok(mut f) = File::open(&final_path) {
                            let _ = f.seek(SeekFrom::Start(offset));
                            file = Some(f);
                            opened_final = true;
                        }
                    }
                }
                let mut read_any = false;
                if let Some(f) = file.as_mut() {
                    loop {
                        shared.wait_for_file_queues(FILE_QUEUE_MAX);
                        match f.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                offset += n as u64;
                                read_any = true;
                                shared.broadcast_file(file_frame(id, FILE_DATA, &buf[..n]));
                            }
                            Err(_) => {
                                file = None;
                                break;
                            }
                        }
                    }
                }
                if st == StreamState::Done && !read_any && opened_final {
                    shared.broadcast_file(file_frame(id, FILE_END, &[]));
                    eprintln!("facet-server: streamed download {name} ({offset} bytes in {:.1}s)", started.elapsed().as_secs_f64());
                    return;
                }
                if st == StreamState::Done && !opened_final && started.elapsed() > Duration::from_secs(10) {
                    break;
                }
                if !read_any {
                    let g = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                    if g.0 == StreamState::Active {
                        let _ = ctrl.wake.wait_timeout(g, Duration::from_millis(40));
                    }
                }
            }
        });
    }

    pub fn finish(&self, browser_id: u64, path: &str) {
        if let Some(ctrl) = self.active.lock().unwrap_or_else(|e| e.into_inner()).remove(&browser_id) {
            let mut g = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = StreamState::Done;
            if !path.is_empty() {
                g.1 = PathBuf::from(path);
            }
            ctrl.wake.notify_all();
        }
    }

    pub fn cancel(&self, browser_id: u64) {
        if let Some(ctrl) = self.active.lock().unwrap_or_else(|e| e.into_inner()).remove(&browser_id) {
            let mut g = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = StreamState::Canceled;
            ctrl.wake.notify_all();
        }
    }
}

fn file_frame(id: u32, op: u8, data: &[u8]) -> Arc<Vec<u8>> {
    let mut p = Vec::with_capacity(5 + data.len());
    p.extend_from_slice(&id.to_le_bytes());
    p.push(op);
    p.extend_from_slice(data);
    Arc::new(frame(KIND_FILE, &p))
}

/// A file name without directories or characters that are trouble on the
/// client's file system.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = base
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "download".into() } else { s }
}

/// Sends a finished download to every connected client. Only files inside
/// `dir` (the browser's download directory) are sent.
pub fn send_download(shared: Arc<Shared>, dir: &Path, path: &str) {
    let path = PathBuf::from(path);
    let (Ok(real), Ok(dir)) = (path.canonicalize(), dir.canonicalize()) else {
        eprintln!("facet-server: download {} not found", path.display());
        return;
    };
    if !real.starts_with(&dir) {
        eprintln!("facet-server: refusing to send {} (outside the download directory)", real.display());
        return;
    }
    thread::spawn(move || {
        let Ok(mut f) = File::open(&real) else { return };
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        let name = safe_name(&real.file_name().unwrap_or_default().to_string_lossy());
        let id = NEXT_DOWNLOAD.fetch_add(1, Ordering::Relaxed);
        eprintln!("facet-server: sending download {name} ({size} bytes)");
        let begin = serde_json::json!({"name": name, "size": size}).to_string();
        shared.broadcast_file(file_frame(id, FILE_BEGIN, begin.as_bytes()));
        let mut buf = vec![0u8; CHUNK];
        loop {
            shared.wait_for_file_queues(FILE_QUEUE_MAX);
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => shared.broadcast_file(file_frame(id, FILE_DATA, &buf[..n])),
                Err(e) => {
                    eprintln!("facet-server: reading download {name}: {e}");
                    break;
                }
            }
        }
        shared.broadcast_file(file_frame(id, FILE_END, &[]));
    });
}

struct Upload {
    dir: PathBuf,
    files: Vec<(PathBuf, File)>,
    /// When set, this upload came from a desktop drag-and-drop at `(x, y)` CSS pixels.
    drop: Option<(f64, f64)>,
}

/// Uploads in progress, by file-picker request id.
pub struct Uploads {
    root: PathBuf,
    /// By (profile id, file-picker request id).
    active: Mutex<HashMap<(String, u64), Upload>>,
}

impl Uploads {
    pub fn new(root: PathBuf) -> Self {
        // Uploads of an earlier server run are no longer referenced.
        let _ = std::fs::remove_dir_all(&root);
        Uploads { root, active: Mutex::new(HashMap::new()) }
    }

    /// Handles one upload message from a client; returns false for messages
    /// that are not about uploads.
    pub fn handle(&self, browser: &Browser, v: &serde_json::Value) -> bool {
        let id = v["id"].as_u64().unwrap_or(0);
        let profile = browser.config().profile_id;
        let key = (profile.clone(), id);
        match v["t"].as_str().unwrap_or("") {
            "upload-begin" => {
                let dir = self.root.join(format!("{profile}-{id}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                let mut files = Vec::new();
                if std::fs::create_dir_all(&dir).is_ok() {
                    for (i, f) in v["files"].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().enumerate() {
                        // Each file in its own directory keeps its name even
                        // when two picked files share one.
                        let sub = dir.join(i.to_string());
                        let path = sub.join(safe_name(f["name"].as_str().unwrap_or("file")));
                        if let Ok(file) = std::fs::create_dir_all(&sub).and_then(|_| File::create(&path)) {
                            files.push((path, file));
                        }
                    }
                }
                let drop = v
                    .get("drop")
                    .and_then(|d| Some((d["x"].as_f64()?, d["y"].as_f64()?)));
                self.active.lock().unwrap().insert(key, Upload { dir, files, drop });
            }
            "upload" => {
                let mut active = self.active.lock().unwrap();
                if let Some(up) = active.get_mut(&key) {
                    let i = v["i"].as_u64().unwrap_or(u64::MAX) as usize;
                    let data = base64::engine::general_purpose::STANDARD.decode(v["d"].as_str().unwrap_or(""));
                    match (up.files.get_mut(i), data) {
                        (Some((_, f)), Ok(d)) => {
                            if let Err(e) = f.write_all(&d) {
                                eprintln!("facet-server: upload {id}: {e}");
                            }
                        }
                        _ => eprintln!("facet-server: upload {id}: bad chunk"),
                    }
                }
            }
            "upload-end" => {
                let up = self.active.lock().unwrap().remove(&key);
                let drop = up.as_ref().and_then(|u| u.drop);
                let paths: Vec<String> = up
                    .map(|u| u.files.into_iter().map(|(p, _)| p.to_string_lossy().into_owned()).collect())
                    .unwrap_or_default();
                eprintln!("facet-server: upload {id}: {} file(s){}", paths.len(), if drop.is_some() { " (drop)" } else { "" });
                if let Some((x, y)) = drop {
                    if !paths.is_empty() {
                        browser.send_input(&serde_json::json!({"t": "drop-files", "x": x, "y": y, "paths": paths}));
                    }
                } else {
                    browser.send_input(&serde_json::json!({"t": "picked", "id": id, "paths": paths}));
                }
            }
            "upload-cancel" => {
                if let Some(up) = self.active.lock().unwrap().remove(&key) {
                    let _ = std::fs::remove_dir_all(up.dir);
                }
                browser.send_input(&serde_json::json!({"t": "picked", "id": id, "paths": []}));
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn names() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("C:\\x\\a?b.txt"), "a_b.txt");
        assert_eq!(safe_name(".."), "download");
        assert_eq!(safe_name("报告.pdf"), "报告.pdf");
    }
}
