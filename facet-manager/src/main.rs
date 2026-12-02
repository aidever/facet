/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Facet Manager: a Tauri shell around `facet_sdk::Manager`. The web UI calls
//! the same API as the local HTTP API (`facet_sdk::controller::call`)
//! through one command, so the UI and third-party programs see the same
//! thing. Viewer windows are `facet-client` processes (bundled next to this
//! program).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};

use facet_sdk::controller;
use facet_sdk::Manager;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager as _, RunEvent, State};
use tauri_plugin_updater::UpdaterExt;

struct App {
    manager: Arc<Manager>,
    api: Mutex<Option<controller::Handle>>,
    api_error: Mutex<String>,
}

impl App {
    /// Starts, restarts or stops the local HTTP API as the settings say.
    fn apply_api_settings(&self) {
        let mut api = self.api.lock().unwrap();
        api.take();
        let mut err = self.api_error.lock().unwrap();
        err.clear();
        let s = match self.manager.store().settings() {
            Ok(s) => s.controller,
            Err(e) => return *err = e.to_string(),
        };
        if !s.enabled {
            return;
        }
        match controller::spawn(self.manager.clone(), &s.listen, &s.secret) {
            Ok(h) => *api = Some(h),
            Err(e) => *err = e.to_string(),
        }
    }
}

/// One API request: `method` and `url` as in the HTTP API (see
/// `facet_sdk::controller`). Runs off the UI thread (it may wait on a server).
#[tauri::command]
async fn api(app: State<'_, Arc<App>>, method: String, url: String, body: Option<Value>) -> Result<Value, Value> {
    let app = app.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let body = body.unwrap_or_else(|| json!({}));
        let r = controller::call(&app.manager, &method, &url, &body);
        if r.is_ok() && method.eq_ignore_ascii_case("PUT") && url.starts_with("/settings") {
            app.apply_api_settings();
        }
        r.map_err(|e| json!({"error": e.to_string(), "kind": e.kind()}))
    })
    .await
    .map_err(|e| json!({"error": e.to_string(), "kind": "internal"}))?
}

/// About this program: version, data directory, viewer and API state.
#[tauri::command]
fn app_info(app: State<'_, Arc<App>>) -> Value {
    let api = app.api.lock().unwrap();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "sdk": facet_sdk::VERSION,
        "data_dir": app.manager.store().dir(),
        "viewer": facet_sdk::viewer::find_binary(),
        "api": api.as_ref().map(|h| h.addr().to_string()),
        "api_error": *app.api_error.lock().unwrap(),
        "os": std::env::consts::OS,
    })
}

/// A new random API secret.
#[tauri::command]
fn new_secret() -> String {
    facet_sdk::store::new_id() + &facet_sdk::store::new_id()
}

#[tauri::command]
fn write_text(path: String, text: String) -> Result<(), String> {
    std::fs::write(&path, text).map_err(|e| format!("{path}: {e}"))
}

#[tauri::command]
fn read_text(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))
}

/// Whether this copy can update itself: the Linux updater only replaces an
/// AppImage (a .deb is updated with the package manager).
fn self_updatable() -> bool {
    !cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some()
}

/// A newer release (GitHub `latest.json`), or null.
#[tauri::command]
async fn check_update(handle: AppHandle) -> Result<Value, String> {
    let up = handle.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    Ok(match up {
        Some(u) => json!({
            "version": u.version, "current": u.current_version, "notes": u.body,
            "date": u.date.map(|d| d.to_string()), "installable": self_updatable(),
        }),
        None => Value::Null,
    })
}

/// Downloads the newer release (checked against the signing key), installs
/// it and starts again. Viewer windows are closed first: the installer
/// replaces the viewer program too.
#[tauri::command]
async fn install_update(handle: AppHandle, app: State<'_, Arc<App>>) -> Result<(), String> {
    if !self_updatable() {
        return Err("这份是用 .deb 安装的：请下载新的 .deb 或 AppImage".into());
    }
    let up = handle.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    let Some(up) = up else { return Err("已是最新版本".into()) };
    let bytes = up.download(|_, _| {}, || {}).await.map_err(|e| format!("下载失败：{e}"))?;
    app.manager.close_all_viewers();
    up.install(bytes).map_err(|e| format!("安装失败：{e}"))?;
    handle.restart();
}

fn main() {
    let manager = match Manager::open_default() {
        Ok(m) => Arc::new(m),
        Err(e) => {
            eprintln!("facet-manager: {e}");
            std::process::exit(1);
        }
    };
    manager.spawn_auto_sync();
    let app = Arc::new(App { manager, api: Mutex::new(None), api_error: Mutex::new(String::new()) });
    app.apply_api_settings();
    let state = app.clone();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(state)
        .invoke_handler(tauri::generate_handler![api, app_info, new_secret, write_text, read_text, check_update, install_update])
        .build(tauri::generate_context!())
        .expect("starting the window")
        .run(move |handle, ev| {
            if let RunEvent::Exit = ev {
                let app = handle.state::<Arc<App>>();
                let close = app.manager.store().settings().map(|s| s.app["close_viewers_on_exit"].as_bool() != Some(false));
                if close.unwrap_or(true) {
                    app.manager.close_all_viewers();
                }
            }
        });
}
