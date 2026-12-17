/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Tokens: the main one (`STATE/token`, or `--token` / `FACET_TOKEN`) may do
//! everything; extra ones (`STATE/tokens.json`) can view and operate a
//! browser, or only watch it, optionally only one profile's browser.
//! Revoking or rotating a token closes the connections made with it.

use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use facet_proto::Link;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MAIN_ID: &str = "main";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Everything, including the control connection.
    Admin,
    /// View and operate the browser.
    Use,
    /// Watch only.
    View,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Admin => "admin",
            Level::Use => "use",
            Level::View => "view",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Extra {
    id: String,
    name: String,
    token: String,
    access: Level,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    expires: Option<u64>,
    /// Unix ms.
    created: u64,
}

/// What a connection's token allows.
#[derive(Clone, Debug)]
pub struct Grant {
    pub id: String,
    pub level: Level,
    /// Only this browser.
    pub profile: Option<String>,
    pub workspace: Option<String>,
}

pub struct Access {
    main: Mutex<String>,
    /// The main token comes from the command line or environment: it cannot
    /// be rotated here.
    fixed: bool,
    extra: Mutex<Vec<Extra>>,
    state: PathBuf,
    /// The link without token and profile (server address and certificate).
    base: Link,
    conns: Mutex<Vec<(u64, String, TcpStream)>>,
    next_conn: AtomicU64,
}

/// Removes its connection from the list when dropped.
pub struct ConnGuard {
    access: Arc<Access>,
    id: u64,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.access.conns.lock().unwrap().retain(|c| c.0 != self.id);
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Access {
    pub fn new(main: String, fixed: bool, state: PathBuf, base: Link) -> Access {
        let extra = std::fs::read_to_string(state.join("tokens.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let a = Access {
            main: Mutex::new(main),
            fixed,
            extra: Mutex::new(extra),
            state,
            base,
            conns: Mutex::new(Vec::new()),
            next_conn: AtomicU64::new(1),
        };
        a.write_link();
        a
    }

    pub fn link(&self, token: &str, profile: Option<&str>) -> Link {
        Link { token: token.to_string(), ..self.base.with_profile(profile) }
    }

    pub fn main_link(&self) -> Link {
        self.link(&self.main.lock().unwrap(), None)
    }

    /// `STATE/link.txt` (`facet-server link`).
    fn write_link(&self) {
        let _ = crate::write_private(&self.state.join("link.txt"), format!("{}\n", self.main_link().to_url()).as_bytes());
    }

    pub fn check(&self, token: &str) -> Option<Grant> {
        if token.is_empty() {
            return None;
        }
        if ct_eq(token.as_bytes(), self.main.lock().unwrap().as_bytes()) {
            return Some(Grant { id: MAIN_ID.into(), level: Level::Admin, profile: None,workspace:None });
        }
        self.extra.lock().unwrap().iter().find(|e| e.expires.is_none_or(|t|t > crate::sysstats::now_ms()) && ct_eq(token.as_bytes(), e.token.as_bytes())).map(|e| Grant {
            id: e.id.clone(),
            level: e.access,
            profile: e.profile.clone(),
            workspace:e.workspace.clone(),
        })
    }

    /// Remembers a connection made with token `grant`, to close it when the
    /// token goes.
    pub fn register(self: &Arc<Self>, grant: &str, tcp: &TcpStream) -> Option<ConnGuard> {
        let s = tcp.try_clone().ok()?;
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        self.conns.lock().unwrap().push((id, grant.to_string(), s));
        Some(ConnGuard { access: self.clone(), id })
    }

    fn close_conns(&self, grant: &str) {
        for (_, g, s) in self.conns.lock().unwrap().iter() {
            if g == grant {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    fn save(&self, extra: &[Extra]) -> Result<(), String> {
        let path = self.state.join("tokens.json");
        let tmp = self.state.join("tokens.json.tmp");
        let text = serde_json::to_string_pretty(extra).map_err(|e| e.to_string())?;
        crate::write_private(&tmp, text.as_bytes()).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn json(&self, e: &Extra) -> Value {
        let mut scoped=self.link(&e.token,e.profile.as_deref());
        scoped.workspace=e.workspace.clone();
        json!({
            "id": e.id, "name": e.name, "access": e.access.name(), "profile": e.profile, "created": e.created,
            "workspace":e.workspace,
            "link":scoped.to_url(),
        })
    }

    pub fn list(&self) -> Value {
        let mut out = vec![json!({
            "id": MAIN_ID, "name": "", "access": "admin", "profile": null, "created": null,
            "link": self.main_link().to_url(), "fixed": self.fixed,
        })];
        out.extend(self.extra.lock().unwrap().iter().map(|e| self.json(e)));
        Value::Array(out)
    }

    pub fn create(&self, name: &str, access: &str, profile: Option<&str>) -> Result<Value, String> {
        self.create_scoped(name,access,profile,None)
    }

    pub fn create_scoped(&self,name:&str,access:&str,profile:Option<&str>,workspace:Option<&str>)->Result<Value,String>{
        self.create_expiring(name,access,profile,workspace,None)
    }
    pub fn create_expiring(&self,name:&str,access:&str,profile:Option<&str>,workspace:Option<&str>,ttl:Option<u64>)->Result<Value,String>{
        if ttl.is_some_and(|t|t==0 || t>86400){return Err("INVALID_TOKEN_TTL".into());}
        if workspace.is_some_and(|w|!facet_proto::valid_profile_id(w)){return Err("INVALID_WORKSPACE".into());}
        let access = match access {
            "use" => Level::Use,
            "view" => Level::View,
            other => return Err(format!("access must be \"use\" or \"view\", not {other:?}")),
        };
        if let Some(p) = profile {
            if !facet_proto::valid_profile_id(p) {
                return Err(format!("bad profile id {p:?}"));
            }
        }
        let mut extra = self.extra.lock().unwrap();
        extra.retain(|e|{let valid=e.expires.is_none_or(|t|t > crate::sysstats::now_ms());if !valid{self.close_conns(&e.id);}valid});
        if extra.len() >= 100 {
            return Err("too many tokens; revoke some first".into());
        }
        let e = Extra {
            id: crate::random_token()[..12].to_string(),
            name: name.trim().chars().take(100).collect(),
            token: crate::random_token(),
            access,
            profile: profile.map(str::to_owned),
            workspace:workspace.map(str::to_owned),
            expires:ttl.map(|t|crate::sysstats::now_ms()+t*1000),
            created: crate::sysstats::now_ms(),
        };
        let mut next = extra.clone();
        next.push(e.clone());
        self.save(&next)?;
        *extra = next;
        Ok(self.json(&e))
    }

    pub fn revoke(&self, id: &str) -> Result<(), String> {
        if id == MAIN_ID {
            return Err("the main token cannot be revoked; rotate it".into());
        }
        let mut extra = self.extra.lock().unwrap();
        let next: Vec<Extra> = extra.iter().filter(|e| e.id != id).cloned().collect();
        if next.len() == extra.len() {
            self.close_conns(id);
            return Err(format!("no token {id}"));
        }
        self.save(&next)?;
        *extra = next;
        drop(extra);
        self.close_conns(id);
        Ok(())
    }

    /// A new main token. Its connections are closed `grace` later (the
    /// caller's own after its reply went out).
    pub fn rotate(self: &Arc<Self>, grace: std::time::Duration) -> Result<Link, String> {
        if self.fixed {
            return Err("the token is set with --token or FACET_TOKEN; change it there".into());
        }
        let t = crate::random_token();
        let path = self.state.join("token");
        crate::write_private(&path, t.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
        *self.main.lock().unwrap() = t;
        self.write_link();
        eprintln!("facet-server: the main token was rotated; the old link no longer works");
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(grace);
            me.close_conns(MAIN_ID);
        });
        Ok(self.main_link())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_tokens_expire_and_cannot_change_scope() {
        let dir=std::env::temp_dir().join(format!("facet-access-scope-{}",std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base=Link{token:String::new(),server:"h:1".into(),cert:"ab".repeat(32),profile:None,workspace:None};
        let a=Access::new("m".repeat(36),false,dir.clone(),base);
        assert!(a.create_expiring("viewer","use",Some("p1"),Some("a"),Some(0)).is_err());
        let t=a.create_expiring("viewer","use",Some("p1"),Some("a"),Some(60)).unwrap();
        let link=Link::parse(t["link"].as_str().unwrap()).unwrap();
        let grant=a.check(&link.token).unwrap();
        assert_eq!(grant.workspace.as_deref(),Some("a"));assert_eq!(link.workspace.as_deref(),Some("a"));
        a.extra.lock().unwrap()[0].expires=Some(0);assert!(a.check(&link.token).is_none());
        let _=std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tokens() {
        let dir = std::env::temp_dir().join(format!("facet-access-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = Link { token: String::new(), server: "h:1".into(), cert: "ab".repeat(32), profile: None, workspace:None };
        let a = Arc::new(Access::new("m".repeat(36), false, dir.clone(), base.clone()));
        assert_eq!(a.check(&"m".repeat(36)).unwrap().level, Level::Admin);
        assert!(a.check("x").is_none() && a.check("").is_none());
        let t = a.create("friend", "view", Some("p1")).unwrap();
        let link = Link::parse(t["link"].as_str().unwrap()).unwrap();
        assert_eq!(link.profile.as_deref(), Some("p1"));
        let g = a.check(&link.token).unwrap();
        assert_eq!((g.level, g.profile.as_deref()), (Level::View, Some("p1")));
        // Kept across restarts.
        let b = Access::new("m".repeat(36), false, dir.clone(), base);
        assert!(b.check(&link.token).is_some());
        a.revoke(t["id"].as_str().unwrap()).unwrap();
        assert!(a.check(&link.token).is_none());
        let new = a.rotate(std::time::Duration::ZERO).unwrap();
        assert!(a.check(&"m".repeat(36)).is_none());
        assert_eq!(a.check(&new.token).unwrap().id, MAIN_ID);
        assert_eq!(std::fs::read_to_string(dir.join("link.txt")).unwrap().trim(), new.to_url());
        assert!(a.create("x", "admin", None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
