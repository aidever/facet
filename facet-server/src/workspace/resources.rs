//! Device-wide admission. The mutex protects only in-memory counters, never
//! browser IPC. An accepted launch holds budget until a subsequent PSS sample
//! has had time to include the new processes. Existing pages, human takeover,
//! recovery and cancellation do not pass this gate.
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const MIB: u64 = 1 << 20;
const SETTLE: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Kind {
    Browser,
    Window,
    Tab,
    Capture,
}

impl Kind {
    fn default_cost(self) -> u64 {
        (match self {
            Self::Browser => 512,
            Self::Window => 128,
            Self::Tab => 64,
            Self::Capture => 24,
        }) * MIB
    }

    fn request(v: &Value) -> Option<Self> {
        match v["op"].as_str()? {
            "create" => Some(Self::Window),
            "act" if v["kind"] == "tab_open" => Some(Self::Tab),
            "observe" if v["image"] == true && v["agent"].is_string() => Some(Self::Capture),
            _ => None,
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Sample {
    pub total: u64,
    pub headroom: u64,
    pub pss: u64,
    pub complete: bool,
    pub mem_stall: f32,
    pub cpu_stall: f32,
    pub cpu_pct: f32,
}

struct Pending {
    kind: Kind,
    estimate: u64,
    start_pss: u64,
    peak_pss: u64,
    isolated: bool,
    settle_at: Option<Instant>,
}

#[derive(Default)]
struct Pool {
    budget: Option<u64>,
    reserve: Option<u64>,
    sample: Option<Sample>,
    pressure: u8,
    last_id: u64,
    pending: HashMap<u64, Pending>,
    peaks: HashMap<Kind, VecDeque<u64>>,
    refusals: u64,
}

fn configured(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()?
        .parse::<u64>()
        .ok()?
        .checked_mul(MIB)
}

static POOL: LazyLock<Mutex<Pool>> = LazyLock::new(|| {
    Mutex::new(Pool {
        budget: configured("FACET_WORKSPACE_BUDGET_MIB").filter(|b| *b > 0),
        reserve: configured("FACET_WORKSPACE_RESERVE_MIB"),
        ..Pool::default()
    })
});

impl Pool {
    fn reserved(&self) -> u64 {
        self.pending.values().map(|p| p.estimate).sum()
    }

    fn budget(&self, s: Sample) -> u64 {
        self.budget
            .unwrap_or(s.total.saturating_mul(7) / 10)
            .min(s.total)
    }

    fn reserve(&self, s: Sample) -> u64 {
        self.reserve
            .unwrap_or((s.total / 10).clamp(64 * MIB, 768 * MIB))
    }

    fn free(&self, s: Sample) -> u64 {
        self.budget(s)
            .saturating_sub(s.pss)
            .min(s.headroom.saturating_sub(self.reserve(s)))
            .saturating_sub(self.reserved())
    }

    fn estimate(&self, kind: Kind) -> u64 {
        let mut costs: Vec<_> = self
            .peaks
            .get(&kind)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        if costs.is_empty() {
            return kind.default_cost();
        }
        costs.sort_unstable();
        let p95 = costs[(costs.len() * 95).div_ceil(100) - 1];
        kind.default_cost().max(p95)
    }

    fn begin(&mut self, kind: Kind) -> Result<u64, String> {
        let estimate = self.estimate(kind);
        let too_many_captures = kind == Kind::Capture
            && self
                .pending
                .values()
                .filter(|p| p.kind == Kind::Capture)
                .count()
                >= 2;
        let denied = self.pressure >= 2
            || too_many_captures
            || self
                .sample
                .map_or(!self.pending.is_empty(), |s| self.free(s) < estimate);
        if denied {
            self.refusals += 1;
            return Err("RESOURCE_BUSY".into());
        }
        let isolated = self.pending.is_empty() && self.sample.is_some_and(|s| s.complete);
        for p in self.pending.values_mut() {
            p.isolated = false;
        }
        self.last_id += 1;
        let start_pss = self.sample.map_or(0, |s| s.pss);
        self.pending.insert(
            self.last_id,
            Pending {
                kind,
                estimate,
                start_pss,
                peak_pss: start_pss,
                isolated,
                settle_at: None,
            },
        );
        Ok(self.last_id)
    }

    fn finish(&mut self, id: u64, accepted: bool, now: Instant) {
        if let Some(p) = self.pending.get_mut(&id) {
            if accepted && p.kind != Kind::Capture {
                p.settle_at = Some(now + SETTLE);
            } else {
                self.pending.remove(&id);
            }
        }
    }

    fn sample(&mut self, s: Sample, now: Instant, external_pressure: u8) -> u8 {
        self.pending.retain(|_, p| {
            p.peak_pss = p.peak_pss.max(s.pss);
            p.isolated &= s.complete;
            if !p.settle_at.is_some_and(|end| end <= now) {
                return true;
            }
            if p.isolated && p.peak_pss > p.start_pss {
                let history = self.peaks.entry(p.kind).or_default();
                if history.len() >= 64 {
                    history.pop_front();
                }
                history.push_back(p.peak_pss - p.start_pss);
            }
            false
        });
        self.sample = Some(s);
        let local = crate::sysstats::pressure_level(self.pressure, s.pss, self.budget(s));
        self.pressure = local.max(external_pressure);
        self.pressure
    }

    fn report(&self) -> Value {
        let Some(s) = self.sample else {
            return json!({"sampling":true});
        };
        json!({
            "sampling":false, "pressure":self.pressure, "pss_bytes":s.pss, "pss_complete":s.complete,
            "budget_bytes":self.budget(s), "headroom_bytes":s.headroom, "reserve_bytes":self.reserve(s),
            "available_bytes":self.free(s), "reserved_bytes":self.reserved(),
            "pending":self.pending.len(), "refusals":self.refusals,
            "window_cost":self.estimate(Kind::Window), "tab_cost":self.estimate(Kind::Tab),
            "browser_cost":self.estimate(Kind::Browser),
            "mem_psi_full_avg10":s.mem_stall, "cpu_psi_some_avg10":s.cpu_stall, "cpu_pct":s.cpu_pct
        })
    }
}

pub fn sample(s: Sample, external_pressure: u8) -> u8 {
    POOL.lock()
        .unwrap()
        .sample(s, Instant::now(), external_pressure)
}

pub fn report() -> Value {
    POOL.lock().unwrap().report()
}

struct Permit {
    id: u64,
    accepted: bool,
}
impl Drop for Permit {
    fn drop(&mut self) {
        POOL.lock()
            .unwrap()
            .finish(self.id, self.accepted, Instant::now());
    }
}

pub fn run<T>(kind: Option<Kind>, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let Some(kind) = kind.filter(|_| super::enabled()) else {
        return work();
    };
    let mut permit = Permit {
        id: POOL.lock().unwrap().begin(kind)?,
        accepted: false,
    };
    let result = work();
    if result.is_ok() || result.as_ref().err().is_some_and(|e| e == "RESULT_UNKNOWN") {
        permit.accepted = true;
    }
    result
}

pub fn request<T>(body: &Value, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    run(Kind::request(body), work)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn normal() -> Sample {
        Sample {
            total: 4096 * MIB,
            headroom: 1550 * MIB,
            pss: 1080 * MIB,
            complete: true,
            ..Default::default()
        }
    }
    #[test]
    fn atomic_reservations_settle_cancel_and_recover() {
        let mut p = Pool {
            budget: Some(1800 * MIB),
            reserve: Some(768 * MIB),
            ..Default::default()
        };
        let t = Instant::now();
        p.sample(normal(), t, 0);
        let req = p.begin(Kind::Browser).unwrap();
        assert_eq!(p.free(normal()), 208 * MIB);
        assert!(p.begin(Kind::Browser).is_err());
        p.finish(req, false, t);
        assert!(p.pending.is_empty());
        let req = p.begin(Kind::Window).unwrap();
        p.finish(req, true, t);
        let peak = Sample {
            pss: 1300 * MIB,
            ..normal()
        };
        p.sample(peak, t + Duration::from_secs(1), 0);
        assert_eq!(p.reserved(), 128 * MIB);
        p.sample(normal(), t + SETTLE, 0);
        assert_eq!(p.reserved(), 0);
        assert_eq!(p.estimate(Kind::Window), 220 * MIB);
        assert_eq!(p.sample(normal(), t + SETTLE, 2), 2);
        assert!(p.begin(Kind::Tab).is_err());
        assert_eq!(p.sample(normal(), t + SETTLE, 0), 0);
        assert!(p.begin(Kind::Tab).is_ok());
    }
    #[test]
    fn cold_start_serializes_and_never_blocks_control() {
        let mut p = Pool::default();
        assert!(p.begin(Kind::Window).is_ok());
        assert!(p.begin(Kind::Window).is_err());
        for op in ["takeover", "revoke", "release", "status", "power", "close"] {
            assert!(Kind::request(&json!({"op":op})).is_none());
        }
    }
    #[test]
    fn only_isolated_samples_train_and_captures_release_immediately() {
        let mut p = Pool::default();
        let t = Instant::now();
        p.sample(normal(), t, 0);
        let a = p.begin(Kind::Window).unwrap();
        let b = p.begin(Kind::Window).unwrap();
        p.finish(a, true, t);
        p.finish(b, true, t);
        p.sample(
            Sample {
                pss: 1600 * MIB,
                ..normal()
            },
            t + SETTLE,
            0,
        );
        assert!(p.peaks.is_empty());
        let one = p.begin(Kind::Capture).unwrap();
        p.begin(Kind::Capture).unwrap();
        assert!(p.begin(Kind::Capture).is_err());
        p.finish(one, true, t);
        p.begin(Kind::Capture).unwrap();
        assert_eq!(p.reserved(), 48 * MIB);
    }
}
