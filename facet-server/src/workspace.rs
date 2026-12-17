//! Private control RPCs. Never put replies, including screenshots, on the view hub.
pub mod resources;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

use std::sync::atomic::{AtomicU8, Ordering};

static PRESSURE: AtomicU8 = AtomicU8::new(0);

pub fn set_pressure(level: u8) {
    PRESSURE.store(level.min(2), Ordering::Relaxed);
}

pub fn idle_delay(pressure: u8) -> u64 {
    #[cfg(debug_assertions)]
    if let Ok(seconds) = std::env::var("FACET_TEST_IDLE_SEC") {
        if let Ok(s) = seconds.parse::<u64>() { return s.clamp(2, 3600) * 1000; }
    }
    match pressure {
        0 => 300_000,
        1 => 90_000,
        _ => 30_000,
    }
}

fn limits(level: u8) -> Value {
    let (spaces, tabs) = match level {
        0 => (4, 12),
        1 => (2, 6),
        _ => (0, 0),
    };
    json!({"pressure":level, "spaces":spaces, "tabs":tabs})
}

static ENABLED: OnceLock<bool> = OnceLock::new();
pub fn configure(enabled: bool) {
    ENABLED.set(enabled).expect("workspace mode already set");
}
pub fn enabled() -> bool {
    ENABLED.get().copied().unwrap_or(false)
}

#[derive(Default)]
pub struct Mailbox(Mutex<HashMap<String, Pending>>);
struct Pending {
    png: String,
    reply: mpsc::SyncSender<Result<Value, String>>,
}

impl Mailbox {
    pub fn request(
        &self,
        body: &Value,
        write: impl FnOnce(&Value) -> bool,
    ) -> Result<Value, String> {
        if !enabled() {
            return Err("WORKSPACES_DISABLED".into());
        }
        if !body.is_object() || body.to_string().len() > 65536 {
            return Err("INVALID_REQUEST".into());
        }
        // Never accept caller-supplied resource limits.
        let mut body = body.clone();
        body["limits"] = limits(PRESSURE.load(Ordering::Relaxed));
        let (tx, rx) = mpsc::sync_channel(1);
        let id = crate::random_token();
        {
            let mut pending = self.0.lock().unwrap();
            if pending.len() >= 12 {
                return Err("RESOURCE_BUSY".into());
            }
            pending.insert(
                id.clone(),
                Pending {
                    png: String::new(),
                    reply: tx,
                },
            );
        }
        let result = if write(&json!({"t":"workspace","rid":id,"body":body})) {
            rx.recv_timeout(Duration::from_secs(15))
                .unwrap_or(Err("RESULT_UNKNOWN".into()))
        } else {
            Err("BROWSER_UNAVAILABLE".into())
        };
        self.0.lock().unwrap().remove(&id);
        result
    }

    pub fn receive(&self, mut event: Value) {
        let Some(id) = event["rid"].as_str().map(String::from) else {
            return;
        };
        let mut pending = self.0.lock().unwrap();
        let Some(p) = pending.get_mut(&id) else {
            return;
        };
        if let Some(part) = event["part"].as_str() {
            if p.png.len() + part.len() <= 6 * 1024 * 1024 {
                p.png.push_str(part);
                return;
            }
            let _ = p.reply.try_send(Err("IMAGE_TOO_LARGE".into()));
        } else if let Some(err) = event["error"].as_str() {
            let _ = p.reply.try_send(Err(err.into()));
        } else {
            let mut data = event["result"].take();
            if !p.png.is_empty() && data.is_object() {
                data["png"] = std::mem::take(&mut p.png).into();
            }
            let _ = p.reply.try_send(Ok(data));
        }
        pending.remove(&id);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chunks_are_not_shared() {
        let m = Mailbox::default();
        let (tx, rx) = mpsc::sync_channel(1);
        m.0.lock().unwrap().insert(
            "one".into(),
            Pending {
                png: String::new(),
                reply: tx,
            },
        );
        m.receive(json!({"rid":"other","part":"private"}));
        m.receive(json!({"rid":"one","part":"a"}));
        m.receive(json!({"rid":"one","part":"b"}));
        m.receive(json!({"rid":"one","result":{"ws":"x"}}));
        assert_eq!(rx.recv().unwrap().unwrap(), json!({"ws":"x","png":"ab"}));
        assert!(m.0.lock().unwrap().is_empty());
    }
}

#[test]
fn pressure_limits_only_new_work() {
    assert_eq!(limits(0), json!({"pressure":0,"spaces":4,"tabs":12}));
    assert_eq!(limits(1), json!({"pressure":1,"spaces":2,"tabs":6}));
    assert_eq!(limits(2), json!({"pressure":2,"spaces":0,"tabs":0}));
}
