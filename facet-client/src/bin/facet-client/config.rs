/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Settings: `facet-client.ini` next to the executable (macOS: next to the .app), else in the per-user
//! config directory (`%APPDATA%\facet`, `~/Library/Application
//! Support/facet`, `~/.config/facet`).
//!
//! ```ini
//! link = facet://TOKEN@HOST:PORT?cert=...   ; printed by facet-server
//! fullscreen = no                          ; start in fullscreen
//! cleartype = yes                          ; subpixel text (default on Windows)
//! clipboard = yes                          ; share the clipboard with the browser
//! audio = yes                              ; play the browser's sound
//! hidpi = yes                              ; render at the display's scale factor
//! latency = yes                            ; show the latency to the server in the title
//! ```

use std::collections::HashMap;
use std::path::PathBuf;

use facet_proto::Link;

use crate::diag::log;

pub const FILE_NAME: &str = "facet-client.ini";

pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("facet"))
}

pub fn data_dir() -> Option<PathBuf> {
    dirs::data_local_dir()
        .map(|d| d.join("facet"))
        .or_else(|| std::env::current_exe().ok()?.parent().map(|p| p.to_path_buf()))
}

pub struct Config {
    pub values: HashMap<String, String>,
    /// Where the settings came from, or where they are saved.
    pub path: Option<PathBuf>,
}

fn parse(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    map
}

impl Config {
    pub fn load() -> Self {
        let exe_dir = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.to_path_buf()));
        let beside = exe_dir.as_ref().map(|d| d.join(FILE_NAME));
        // macOS: the program runs from X.app/Contents/MacOS; the file sits
        // next to the .app.
        let beside_app = exe_dir
            .as_ref()
            .and_then(|d| d.ancestors().find(|a| a.extension().is_some_and(|x| x == "app")))
            .and_then(|app| Some(app.parent()?.join(FILE_NAME)));
        let user = config_dir().map(|d| d.join(FILE_NAME));
        for path in [beside, beside_app, user.clone()].into_iter().flatten() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                log(&format!("settings from {}", path.display()));
                return Config { values: parse(&text), path: Some(path) };
            }
        }
        Config { values: HashMap::new(), path: user }
    }

    /// The value as written, lower case.
    pub fn get(&self, key: &str) -> Option<String> {
        self.values.get(key).map(|v| v.trim().to_ascii_lowercase())
    }

    /// `no`/`off`/`false`/`0` -> false, anything else -> true.
    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.values
            .get(key)
            .map_or(default, |v| !matches!(v.to_ascii_lowercase().as_str(), "no" | "off" | "false" | "0"))
    }

    /// The configured link: `None` if there is none, `Some(None)` if it is
    /// not a valid link.
    pub fn link(&self) -> Option<Option<Link>> {
        self.values.get("link").filter(|l| !l.is_empty()).map(|l| Link::parse(l))
    }

    /// Stores the link, keeping the other settings (and comments) of the file.
    pub fn save_link(&mut self, link: &Link) -> std::io::Result<PathBuf> {
        let path = self.path.clone().ok_or_else(|| std::io::Error::other("no config directory"))?;
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let mut out: Vec<String> =
            old.lines().filter(|l| !l.trim_start().to_ascii_lowercase().starts_with("link")).map(str::to_owned).collect();
        if out.is_empty() {
            out.push("; Facet client settings (see README)".into());
        }
        out.insert(out.len().min(1), format!("link = {}", link.to_url()));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, out.join("\n") + "\n")?;
        self.values.insert("link".into(), link.to_url());
        Ok(path)
    }
}

/// The facet:// link in copied text: `None` if there is none, `Some(None)` if
/// it is not complete. Tolerates quotes or backticks around it and a link
/// broken over several lines (terminals wrap long lines).
fn link_in_text(text: &str) -> Option<Option<Link>> {
    let start = text.find("facet://")?;
    let quote = |c: char| matches!(c, '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']');
    let mut words = text[start..].split_whitespace();
    let mut link = String::new();
    for word in words.by_ref().take(8) {
        link.push_str(word.trim_matches(quote));
        if let Some(l) = Link::parse(&link) {
            return Some(Some(l));
        }
    }
    Some(None)
}

/// First run: no link configured. A link in the clipboard (the user copied
/// what the server printed) is offered; otherwise the user is told where to
/// get one.
pub fn first_run(cfg: &mut Config) -> Option<Link> {
    let clip = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
    let found = link_in_text(&clip);
    match found {
        Some(Some(link)) => {
            let ok = rfd::MessageDialog::new()
                .set_title("Facet")
                .set_level(rfd::MessageLevel::Info)
                .set_description(format!(
                    "Connect to the Facet server at {} using the link in the clipboard?\n\nThe link is saved, so next time the client connects directly.",
                    link.server
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .show();
            if ok != rfd::MessageDialogResult::Yes {
                return None;
            }
            match cfg.save_link(&link) {
                Ok(p) => log(&format!("link saved to {}", p.display())),
                Err(e) => log(&format!("could not save the link: {e}")),
            }
            Some(link)
        }
        Some(None) => {
            crate::diag::message_box("The clipboard holds an facet:// link, but it is not complete. Copy the whole line that facet-server printed.");
            None
        }
        None => {
            let place = cfg.path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| FILE_NAME.into());
            crate::diag::message_box(&format!(
                "No server configured.\n\n\
                 On the server, run:  facet-server link\n\
                 copy the facet://… link it prints, and start Facet again: it picks the link up from the clipboard.\n\n\
                 (Or write  link = facet://…  into {place})"
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::link_in_text;

    #[test]
    fn clipboard_link() {
        let cert = "ab".repeat(32);
        let whole = format!("facet://tok@1.2.3.4:7878?cert={cert}");
        for text in [
            whole.clone(),
            format!("link = {whole}\nfullscreen = no"),
            format!("`{whole}`"),
            format!("facet://tok@1.2.3.4:7878?cert={}\n{}", &cert[..30], &cert[30..]),
        ] {
            assert_eq!(link_in_text(&text).unwrap().unwrap().to_url(), whole, "{text}");
        }
        assert!(link_in_text("facet://tok@1.2.3.4:7878").unwrap().is_none());
        assert!(link_in_text("nothing here").is_none());
    }
}
