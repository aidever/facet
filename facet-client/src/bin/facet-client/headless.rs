/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! `facet-client core`: no window, the local HTTP API of `facet_sdk::controller`
//! for other programs (like a Clash core with its external controller).
//!
//! ```text
//! facet-client core [--dir DIR] [--controller 127.0.0.1:9095] [--secret SECRET]
//! ```
//!
//! The secret comes from `--secret`, `$FACET_SECRET` or the store's settings;
//! without one a random one is made, saved and printed. Viewer windows the
//! API opens are this program again.

use std::sync::Arc;

use facet_sdk::{Manager, Store};

fn fail(msg: String) -> ! {
    eprintln!("facet-client core: {msg}");
    std::process::exit(2);
}

pub fn run(args: Vec<String>) {
    #[cfg(windows)]
    unsafe {
        // A GUI program: print to the console it was started from.
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
    let mut dir = None;
    let mut listen = None;
    let mut secret = std::env::var("FACET_SECRET").ok().filter(|s| !s.is_empty());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| fail(format!("{a} needs a value")));
        match a.as_str() {
            "-d" | "--dir" => dir = Some(val()),
            "--controller" | "--listen" => listen = Some(val()),
            "--secret" => secret = Some(val()),
            "-h" | "--help" => {
                println!("{}", crate::USAGE);
                return;
            }
            _ => fail(format!("unknown argument {a}")),
        }
    }
    let store = Store::open(dir.map(Into::into).unwrap_or_else(Store::default_dir)).unwrap_or_else(|e| fail(e.to_string()));
    let mut settings = store.settings().unwrap_or_else(|e| fail(format!("settings: {e}")));
    let listen = listen.unwrap_or_else(|| settings.controller.listen.clone());
    let secret = match secret.or_else(|| Some(settings.controller.secret.clone()).filter(|s| !s.is_empty())) {
        Some(s) => s,
        None => {
            let s = format!("{}{}", facet_sdk::store::new_id(), facet_sdk::store::new_id());
            settings.controller.secret = s.clone();
            store.save_settings(&settings).unwrap_or_else(|e| fail(format!("save settings: {e}")));
            println!("made a new API secret (saved in {}):", store.dir().join("settings.json").display());
            s
        }
    };
    let dir = store.dir().to_path_buf();
    let manager = Arc::new(Manager::new(store));
    // Viewer windows are this program.
    manager.set_viewer_binary(std::env::current_exe().ok());
    manager.spawn_auto_sync();
    let (c, addr) = facet_sdk::controller::Controller::bind(&listen, &secret).unwrap_or_else(|e| fail(e.to_string()));
    println!("facet-client {} core: API on http://{addr}  (data in {})", env!("CARGO_PKG_VERSION"), dir.display());
    println!("Authorization: Bearer {secret}");
    c.run(manager, secret);
}
