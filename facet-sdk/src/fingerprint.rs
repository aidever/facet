/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Browser fingerprints as `facet-fingerprint` makes them: environment
//! variables for Camoufox (its configuration split over `CAMOU_CONFIG_1`,
//! `CAMOU_CONFIG_2`, ...) and Firefox preferences.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Error, Result};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fingerprint {
    pub env: BTreeMap<String, String>,
    pub prefs: Map<String, Value>,
}

/// The parts of a fingerprint people look at.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Summary {
    /// windows, macos or linux
    pub os: String,
    pub user_agent: String,
    pub platform: String,
    pub screen: [u32; 2],
    pub timezone: String,
    pub locale: String,
    pub webgl_vendor: String,
    pub webgl_renderer: String,
    pub cores: u32,
    pub fonts: usize,
    /// The address WebRTC shows, if the fingerprint sets one.
    pub webrtc_ip: String,
}

impl Fingerprint {
    /// `{"env": {...}, "prefs": {...}}`, or a plain object of environment
    /// variables.
    pub fn from_json(v: &Value) -> Result<Fingerprint> {
        let obj = v.as_object().ok_or_else(|| Error::Invalid("a fingerprint is a JSON object".into()))?;
        let env_obj = obj.get("env").and_then(|e| e.as_object()).unwrap_or(obj);
        let env: BTreeMap<String, String> = env_obj
            .iter()
            .filter(|(k, _)| *k != "prefs")
            .map(|(k, v)| (k.clone(), v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())))
            .collect();
        if !env.keys().any(|k| k.starts_with("CAMOU_CONFIG")) {
            return Err(Error::Invalid("not a fingerprint: it has no CAMOU_CONFIG_1 (make one with facet-fingerprint)".into()));
        }
        let prefs = obj.get("prefs").and_then(|p| p.as_object()).cloned().unwrap_or_default();
        Ok(Fingerprint { env, prefs })
    }

    /// Camoufox's configuration (navigator, screen, WebGL, fonts...).
    pub fn config(&self) -> Option<Value> {
        let mut json = String::new();
        for i in 1.. {
            match self.env.get(&format!("CAMOU_CONFIG_{i}")) {
                Some(part) => json.push_str(part),
                None => break,
            }
        }
        serde_json::from_str(&json).ok()
    }

    /// Replaces Camoufox's configuration (split as Camoufox does).
    pub fn set_config(&mut self, config: &Value) {
        self.env.retain(|k, _| !k.starts_with("CAMOU_CONFIG_"));
        let s = config.to_string();
        // Camoufox splits at 2047 bytes on Windows hosts, 32767 elsewhere;
        // the smaller works everywhere.
        let mut start = 0;
        let mut i = 1;
        while start < s.len() {
            let mut end = (start + 2047).min(s.len());
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            self.env.insert(format!("CAMOU_CONFIG_{i}"), s[start..end].to_string());
            start = end;
            i += 1;
        }
    }

    pub fn summary(&self) -> Summary {
        let c = self.config().unwrap_or_default();
        let s = |k: &str| c[k].as_str().unwrap_or("").to_string();
        let ua = s("navigator.userAgent");
        let os = if let Some(name) = self.env.get("FONTCONFIG_FILE").and_then(|p| p.rsplit(['/', '\\']).next()) {
            ["windows", "macos", "linux"].into_iter().find(|o| name == format!("fonts-{o}.conf")).map(str::to_owned)
        } else {
            None
        }
        .unwrap_or_else(|| {
            if ua.contains("Windows") {
                "windows"
            } else if ua.contains("Macintosh") {
                "macos"
            } else {
                "linux"
            }
            .into()
        });
        let lang = s("locale:language");
        let region = s("locale:region");
        Summary {
            os,
            user_agent: ua,
            platform: s("navigator.platform"),
            screen: [c["screen.width"].as_u64().unwrap_or(0) as u32, c["screen.height"].as_u64().unwrap_or(0) as u32],
            timezone: s("timezone"),
            locale: if region.is_empty() { lang } else { format!("{lang}-{region}") },
            webgl_vendor: s("webGl:vendor"),
            webgl_renderer: s("webGl:renderer"),
            cores: c["navigator.hardwareConcurrency"].as_u64().unwrap_or(0) as u32,
            fonts: c["fonts"].as_array().map_or(0, |f| f.len()),
            webrtc_ip: s("webrtc:ipv4"),
        }
    }

    /// The proxy settings a fingerprint was made with
    /// (`http://HOST:PORT` / `socks5://HOST:PORT`), if any.
    pub fn proxy(&self) -> Option<String> {
        let p = &self.prefs;
        if p.get("network.proxy.type").and_then(|v| v.as_i64()) != Some(1) {
            return None;
        }
        if let (Some(h), Some(port)) = (p.get("network.proxy.socks").and_then(|v| v.as_str()), p.get("network.proxy.socks_port")) {
            let v = if p.get("network.proxy.socks_version").and_then(|v| v.as_i64()) == Some(4) { "socks4" } else { "socks5" };
            return Some(format!("{v}://{h}:{port}"));
        }
        let h = p.get("network.proxy.http").and_then(|v| v.as_str())?;
        Some(format!("http://{h}:{}", p.get("network.proxy.http_port")?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summary_and_split() {
        let cfg = json!({
            "navigator.userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:135.0) Gecko/20100101 Firefox/135.0",
            "navigator.platform": "Win32", "screen.width": 1920, "screen.height": 1080, "timezone": "Europe/Berlin",
            "locale:language": "de", "locale:region": "DE", "fonts": ["Arial", "Calibri"], "pad": "ü".repeat(3000),
        });
        let mut fp = Fingerprint::default();
        fp.set_config(&cfg);
        assert!(fp.env.len() > 2);
        assert_eq!(fp.config().unwrap(), cfg);
        let s = fp.summary();
        assert_eq!((s.os.as_str(), s.screen, s.locale.as_str(), s.fonts), ("windows", [1920, 1080], "de-DE", 2));
        let v = serde_json::to_value(&fp).unwrap();
        assert_eq!(Fingerprint::from_json(&v).unwrap(), fp);
        assert!(Fingerprint::from_json(&json!({"a": 1})).is_err());
    }

    #[test]
    fn proxy_from_prefs() {
        let mut fp = Fingerprint::default();
        fp.prefs.insert("network.proxy.type".into(), json!(1));
        fp.prefs.insert("network.proxy.socks".into(), json!("1.2.3.4"));
        fp.prefs.insert("network.proxy.socks_port".into(), json!(1080));
        assert_eq!(fp.proxy().as_deref(), Some("socks5://1.2.3.4:1080"));
    }
}
