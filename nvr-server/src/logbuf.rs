/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The recent log for clients (control `logs`): standard error, which the
//! browser and PulseAudio inherit, goes through a pipe; every line is passed
//! on to the original standard error (journald, docker logs) and kept here.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const KEEP: usize = 3000;

static LINES: Mutex<VecDeque<(u64, String)>> = Mutex::new(VecDeque::new());

/// Starts capturing; without it `tail` only returns nothing.
pub fn capture() {
    unsafe {
        let mut fds = [0i32; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        let original = libc::dup(2);
        if original < 0 || libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            return;
        }
        libc::close(fds[1]);
        // Not inherited by the browser: it writes to fd 2, the pipe.
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(original, libc::F_SETFD, libc::FD_CLOEXEC);
        let read = File::from_raw_fd(fds[0]);
        let mut out = File::from_raw_fd(original);
        std::thread::Builder::new()
            .name("log".into())
            .spawn(move || {
                let mut r = BufReader::with_capacity(1 << 16, read);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match r.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let _ = out.write_all(&line);
                    push(String::from_utf8_lossy(&line).trim_end().to_string());
                }
            })
            .ok();
    }
}

fn push(line: String) {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let mut l = LINES.lock().unwrap_or_else(|e| e.into_inner());
    if l.len() >= KEEP {
        l.pop_front();
    }
    l.push_back((ms, line));
}

/// The last `n` lines, oldest first, with their time (Unix ms).
pub fn tail(n: usize) -> Vec<(u64, String)> {
    let l = LINES.lock().unwrap_or_else(|e| e.into_inner());
    l.iter().skip(l.len().saturating_sub(n)).cloned().collect()
}
