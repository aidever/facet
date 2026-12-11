/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Native local OS integrations: opening downloaded files, revealing files in
//! Finder / Explorer / Linux file managers, launching allowlisted external app
//! links (`mailto:`, `zoommtg:`, `vscode:`, ...), and sending non-blocking OS
//! desktop notifications with full Unicode support.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use crate::diag::log;

/// Safe external URI schemes that may be handed off to the local OS handler.
const ALLOWED_SCHEMES: &[&str] = &[
    "mailto:",
    "tel:",
    "zoommtg:",
    "zoomus:",
    "tg:",
    "slack:",
    "vscode:",
    "vscode-insiders:",
    "cursor:",
    "feishu:",
    "lark:",
    "dingtalk:",
    "weixin:",
    "wechat:",
    "msteams:",
    "discord:",
    "obsidian:",
    "notion:",
    "spotify:",
    "figma:",
];

/// Returns true if `url` uses an allowlisted external app scheme and contains
/// no control characters.
pub fn is_safe_external_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(|c| c.is_control()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    ALLOWED_SCHEMES.iter().any(|s| lower.starts_with(s))
}

#[cfg(windows)]
fn hide_console(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

#[cfg(not(windows))]
fn hide_console(cmd: &mut Command) -> &mut Command {
    cmd
}

/// Opens `path` with the local OS default application (non-blocking).
pub fn open_file(path: &Path) {
    let path = path.to_path_buf();
    thread::spawn(move || {
        let res = {
            #[cfg(target_os = "macos")]
            {
                Command::new("open").arg(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
            }
            #[cfg(windows)]
            {
                let mut cmd = Command::new("cmd");
                hide_console(&mut cmd);
                cmd.args(["/C", "start", ""])
                    .arg(&path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                Command::new("xdg-open").arg(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
            }
        };
        if let Err(e) = res {
            log(&format!("local_os: open_file {}: {e}", path.display()));
        }
    });
}

/// Reveals and selects `path` in the local OS file manager (Finder / Explorer / DBus FileManager1).
pub fn reveal_in_folder(path: &Path) {
    let path = path.to_path_buf();
    thread::spawn(move || {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("open")
                .arg("-R")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut arg = std::ffi::OsString::from("/select,");
            arg.push(&path);
            let mut cmd = Command::new("explorer.exe");
            // `/select,<path>` must be passed verbatim to explorer.exe.
            cmd.raw_arg(format!("/select,\"{}\"", path.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = arg;
            let _ = cmd.spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let uri = format!("file://{}", path.display());
            let dbus_ok = Command::new("dbus-send")
                .args([
                    "--session",
                    "--dest=org.freedesktop.FileManager1",
                    "--type=method_call",
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1.ShowItems",
                    &format!("array:string:{uri}"),
                    "string:",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !dbus_ok {
                let dir = path.parent().unwrap_or(&path);
                let _ = Command::new("xdg-open")
                    .arg(dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    });
}

/// Opens an allowlisted external protocol URL with the local OS handler.
pub fn open_external_url(url: &str) -> bool {
    if !is_safe_external_url(url) {
        log(&format!("local_os: blocked external url: {url}"));
        return false;
    }
    let url = url.trim().to_owned();
    thread::spawn(move || {
        let res = {
            #[cfg(target_os = "macos")]
            {
                Command::new("open").arg(&url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
            }
            #[cfg(windows)]
            {
                let mut cmd = Command::new("rundll32.exe");
                hide_console(&mut cmd);
                cmd.args(["url.dll,FileProtocolHandler", &url])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                Command::new("xdg-open").arg(&url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
            }
        };
        if let Err(e) = res {
            log(&format!("local_os: open_external_url {url}: {e}"));
        }
    });
    true
}

/// Sends a non-blocking native OS desktop notification (supports full UTF-8 / CJK).
pub fn notify(title: &str, body: &str) {
    let title: String = title.chars().filter(|c| !c.is_control()).take(120).collect();
    let body: String = body.chars().filter(|c| !c.is_control() || *c == ' ').take(280).collect();
    if title.is_empty() && body.is_empty() {
        return;
    }
    thread::spawn(move || {
        #[cfg(target_os = "macos")]
        {
            let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!("display notification \"{}\" with title \"{}\"", esc(&body), esc(&title));
            let _ = Command::new("osascript")
                .args(["-e", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = Command::new("notify-send")
                .args(["-a", "Facet", &title, &body])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            let esc = |s: &str| s.replace('\'', "''");
            let ps = format!(
                "Add-Type -AssemblyName System.Windows.Forms; \
                 $n = New-Object System.Windows.Forms.NotifyIcon; \
                 $n.Icon = [System.Drawing.SystemIcons]::Information; \
                 $n.Visible = $true; \
                 $n.ShowBalloonTip(4000, '{}', '{}', [System.Windows.Forms.ToolTipIcon]::Info); \
                 Start-Sleep -Milliseconds 4200; \
                 $n.Dispose()",
                esc(&title),
                esc(&body)
            );
            let mut cmd = Command::new("powershell.exe");
            hide_console(&mut cmd);
            let _ = cmd
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_url_allowlist() {
        assert!(is_safe_external_url("mailto:hi@example.com"));
        assert!(is_safe_external_url("ZOOMMTG://zoom.us/join?confno=123"));
        assert!(is_safe_external_url("vscode://file/tmp/a.rs:10"));
        assert!(is_safe_external_url("feishu://open"));
        assert!(!is_safe_external_url("file:///etc/passwd"));
        assert!(!is_safe_external_url("javascript:alert(1)"));
        assert!(!is_safe_external_url("https://example.com"));
        assert!(!is_safe_external_url("mailto:a@b.com\nrm -rf /"));
    }
}
