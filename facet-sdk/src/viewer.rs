/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Viewer windows: the `facet-client` program (WebRender/SWGL rendering of
//! the remote browser), started as a separate process. The link goes in
//! the environment (`FACET_LINK`), not the command line other users can see.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use facet_proto::Link;

use crate::store::ViewerOptions;

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "facet-client.exe"
    } else {
        "facet-client"
    }
}

/// `$FACET_CLIENT`, else `facet-client` next to this program (where installers
/// put it), else on `PATH`.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FACET_CLIENT").map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let me = std::env::current_exe().ok();
    if let Some(dir) = me.as_ref().and_then(|e| e.parent()) {
        let p = dir.join(exe_name());
        // Also this program itself, when it is facet-client (core).
        if p.is_file() {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(exe_name())).find(|p| p.is_file()))
}

/// Starts a viewer window for `link`. Its messages go to `log` (appended),
/// if given.
pub fn spawn(binary: &std::path::Path, link: &Link, opts: &ViewerOptions, title: &str, log: Option<&std::path::Path>) -> std::io::Result<Child> {
    let yn = |b: bool| if b { "yes" } else { "no" };
    let gpu = match opts.gpu.as_str() {
        "on" | "off" => opts.gpu.as_str(),
        _ => "auto",
    };
    let mut c = Command::new(binary);
    c.env("FACET_LINK", link.to_url())
        .arg("--title")
        .arg(title)
        .args(["--set", &format!("hidpi={}", yn(opts.hidpi))])
        .args(["--set", &format!("cleartype={}", yn(opts.cleartype))])
        .args(["--set", &format!("audio={}", yn(opts.audio))])
        .args(["--set", &format!("clipboard={}", yn(opts.clipboard))])
        .args(["--set", &format!("fullscreen={}", yn(opts.fullscreen))])
        .args(["--set", &format!("latency={}", yn(opts.latency))])
        .args(["--set", &format!("gpu={gpu}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(f) = log.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok()) {
        c.stderr(f);
    }
    c.spawn()
}
