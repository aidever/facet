/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Workspace RPCs on a dedicated `facet-server --workspaces`.
//!
//! The control connection is an administrator credential. Keep it in a
//! trusted broker and give agents only a scoped session in that broker.
//! A revision is single-use for mutations. On an unknown outcome, observe
//! the page or request human help instead of retrying a submission.

use crate::{Control, Error, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

pub const PROTOCOL: &str = "facet.workspace.v1";

pub struct Workspace<'a> {
    control: &'a Control,
    profile: &'a str,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Space {
    pub ws: String,
    pub epoch: u64,
    pub owner: String,
    pub origin: String,
    pub has_agent: bool,
}

#[derive(Clone, Deserialize)]
pub struct Listing {
    pub protocol: String,
    pub capabilities: Vec<String>,
    pub spaces: Vec<Space>,
}

#[derive(Clone, Deserialize)]
pub struct Tab {
    pub id: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

#[derive(Clone, Deserialize)]
pub struct Node {
    #[serde(rename = "ref")]
    pub reference: String,
    pub role: String,
    pub name: String,
    pub bounds: [f64; 4],
    pub secret: bool,
}

#[derive(Deserialize)]
pub struct Observation {
    pub rev: String,
    pub epoch: u64,
    pub url: String,
    pub title: String,
    pub text: String,
    pub nodes: Vec<Node>,
    pub tabs: Vec<Tab>,
    pub restricted: bool,
    /// Raw PNG base64. Sensitive frames are omitted for agents.
    pub png: Option<String>,
}

/// Does not implement Debug because it carries a scoped credential.
pub struct Target<'a> {
    pub ws: &'a str,
    pub epoch: u64,
    pub agent: Option<&'a str>,
}

/// Native and semantic actions. Coordinate input is reserved for humans.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action<'a> {
    Click {
        #[serde(rename = "ref")]
        reference: &'a str,
    },
    Fill {
        #[serde(rename = "ref")]
        reference: &'a str,
        text: &'a str,
    },
    Scroll {
        dy: i32,
    },
    Navigate {
        url: &'a str,
    },
    TabOpen {
        url: &'a str,
    },
    TabSelect {
        tab: &'a str,
    },
    TabClose {
        tab: &'a str,
    },
    Pointer {
        x: f64,
        y: f64,
    },
}

impl<'a> Workspace<'a> {
    pub fn new(control: &'a Control, profile: &'a str) -> Self {
        Self { control, profile }
    }

    fn request<T: DeserializeOwned>(&self, body: Value) -> Result<T> {
        let value = self.control.request(
            "workspace",
            json!({"profile":self.profile,"body":body}),
            Duration::from_secs(20),
        )?;
        serde_json::from_value(value).map_err(|e| Error::Invalid(e.to_string()))
    }

    fn target(target: &Target<'_>, op: &str) -> Value {
        let mut v = json!({"op":op,"ws":target.ws,"epoch":target.epoch});
        if let Some(key) = target.agent {
            v["agent"] = key.into();
        }
        v
    }

    pub fn list(&self) -> Result<Listing> {
        self.request(json!({"op":"list"}))
    }

    pub fn create(&self, url: &str) -> Result<Space> {
        self.request(json!({"op":"create","url":url}))
    }

    /// Agents may explicitly request a permitted PNG. Human observations contain metadata only;
    /// human viewing uses the continuous workspace stream.
    pub fn observe(&self, target: &Target<'_>, image: bool) -> Result<Observation> {
        let mut body = Self::target(target, "observe");
        body["image"] = image.into();
        self.request(body)
    }

    pub fn act(&self, target: &Target<'_>, rev: &str, action: Action<'_>) -> Result<Value> {
        let mut body = Self::target(target, "act");
        body["rev"] = rev.into();
        for (k, v) in serde_json::to_value(action).unwrap().as_object().unwrap() {
            body[k] = v.clone();
        }
        self.request(body)
    }

    /// Select an authorized stable tab even after the old page navigated away.
    pub fn select_tab(&self, target: &Target<'_>, tab: &str) -> Result<Value> {
        self.act(target, "", Action::TabSelect { tab })
    }

    /// Human control commands use an unscoped target on this admin channel.
    pub fn takeover(&self, target: &Target<'_>) -> Result<Space> {
        self.request(Self::target(target, "takeover"))
    }
    pub fn resume(&self, target: &Target<'_>) -> Result<Space> {
        self.request(Self::target(target, "resume"))
    }
    pub fn revoke(&self, target: &Target<'_>) -> Result<Space> {
        self.request(Self::target(target, "revoke"))
    }
    pub fn close(&self, target: &Target<'_>) -> Result<Value> {
        self.request(Self::target(target, "close"))
    }
    pub fn release(&self, target: &Target<'_>) -> Result<Space> {
        self.request(Self::target(target, "release"))
    }
    pub fn yield_to_human(&self, target: &Target<'_>) -> Result<Space> {
        self.request(Self::target(target, "yield"))
    }
    pub fn assign(&self, target: &Target<'_>, key: &str, origin: &str) -> Result<Space> {
        let mut body = Self::target(target, "assign");
        body["key"] = key.into();
        body["origin"] = origin.into();
        self.request(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actions_match_wire_contract() {
        let action = serde_json::to_value(Action::Fill {
            reference: "e0",
            text: "hello",
        })
        .unwrap();
        assert_eq!(action, json!({"kind":"fill","ref":"e0","text":"hello"}));
        assert_eq!(
            Workspace::target(
                &Target {
                    ws: "w",
                    epoch: 4,
                    agent: None
                },
                "observe"
            ),
            json!({"op":"observe","ws":"w","epoch":4})
        );
    }
    #[test]
    #[ignore = "requires a disposable --workspaces server and loopback fixture"]
    fn live_workspace_contract() {
        let link = std::fs::read_to_string(std::env::var("FACET_TEST_LINK_FILE").unwrap()).unwrap();
        let control = Control::connect(&crate::Link::parse(link.trim()).unwrap()).unwrap();
        let workspace = Workspace::new(&control, "default");
        assert_eq!(workspace.list().unwrap().protocol, PROTOCOL);
        let created = workspace
            .create(&std::env::var("FACET_TEST_ORIGIN").unwrap())
            .unwrap();
        let target = Target {
            ws: &created.ws,
            epoch: created.epoch,
            agent: None,
        };
        let result = (|| -> Result<()> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let view = loop {
                match workspace.observe(&target, true) {
                    Ok(view) => break view,
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(100))
                    }
                    Err(e) => return Err(e),
                }
            };
            assert!(view.png.is_none(), "human observation must not capture images");
            assert_eq!(view.tabs.len(), 1);
            workspace.select_tab(&target, &view.tabs[0].id)?;
            Ok(())
        })();
        workspace.close(&target).unwrap();
        result.unwrap();
    }
}
