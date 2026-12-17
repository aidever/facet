//! Linux workspace pressure signals. Read both the host and every visible
//! cgroup v2 ancestor. A child can be unlimited under a constrained parent.
use super::{read, Procs};
use crate::workspace::resources::Sample;
use std::{collections::HashMap, path::PathBuf, time::Instant};

#[derive(Default)]
pub(super) struct Sampler {
    cpu: HashMap<PathBuf, (u64, Instant)>,
}

fn stat(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut f = line.split_whitespace();
        (f.next()? == name)
            .then(|| f.next()?.parse().ok())
            .flatten()
    })
}

fn psi(text: &str, name: &str) -> f32 {
    text.lines()
        .find_map(|line| {
            let mut f = line.split_whitespace();
            if f.next()? != name {
                return None;
            }
            f.find_map(|field| field.strip_prefix("avg10=")?.parse::<f32>().ok())
        })
        .unwrap_or_default()
}

fn ancestors(spec: &str) -> Vec<PathBuf> {
    let root = PathBuf::from("/sys/fs/cgroup");
    let mut path = spec
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .filter(|s| !s.starts_with('/') && !s.split('/').any(|x| x == ".."))
        .map(|p| root.join(p))
        .unwrap_or_else(|| root.clone());
    let mut result = vec![];
    while path.starts_with(&root) {
        result.push(path.clone());
        if path == root || !path.pop() {
            break;
        }
    }
    result
}

fn pss(table: &Procs, root: u32) -> (u64, bool) {
    let mut bytes = 0;
    let mut complete = true;
    for (&pid, &(_, rss)) in &table.usage {
        let mut p = pid;
        for _ in 0..64 {
            if p == root {
                if let Some(kb) = stat(&read(&format!("/proc/{pid}/smaps_rollup")), "Pss:") {
                    bytes += kb * 1024;
                } else if rss > 0 {
                    // Do not label an RSS fallback as a complete PSS reading.
                    bytes += rss;
                    complete = false;
                }
                break;
            }
            let Some(&parent) = table.parent.get(&p) else {
                break;
            };
            p = parent;
        }
    }
    (bytes, complete && bytes > 0)
}

impl Sampler {
    pub(super) fn measure(&mut self, table: &Procs, host: (u64, u64), cpu: f32) -> (Sample, u8) {
        let (used, total) = host;
        let (pss, complete) = pss(table, std::process::id());
        let mut s = Sample {
            pss,
            complete,
            total,
            headroom: total.saturating_sub(used),
            cpu_pct: cpu,
            mem_stall: psi(&read("/proc/pressure/memory"), "full"),
            cpu_stall: psi(&read("/proc/pressure/cpu"), "some"),
        };
        let mut pressure = super::pressure_level(0, used, total);
        let groups = ancestors(&read("/proc/self/cgroup"));
        self.cpu.retain(|path, _| groups.contains(path));
        for dir in groups {
            let field = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
            let limit = ["memory.max", "memory.high"]
                .iter()
                .filter_map(|key| field(key).trim().parse::<u64>().ok())
                .filter(|&n| n > 0)
                .min();
            if let (Some(limit), Ok(current)) =
                (limit, field("memory.current").trim().parse::<u64>())
            {
                let inactive = stat(&field("memory.stat"), "inactive_file").unwrap_or_default();
                let bytes = current.saturating_sub(inactive);
                s.total = s.total.min(limit);
                s.headroom = s.headroom.min(limit.saturating_sub(bytes));
                pressure = pressure.max(super::pressure_level(0, bytes, limit));
            }
            s.mem_stall = s.mem_stall.max(psi(&field("memory.pressure"), "full"));
            s.cpu_stall = s.cpu_stall.max(psi(&field("cpu.pressure"), "some"));
            let max = field("cpu.max");
            let Some((a, b)) = max.trim().split_once(' ') else {
                continue;
            };
            let (Ok(quota), Ok(period)) = (a.parse::<u64>(), b.parse::<u64>()) else {
                continue;
            };
            if quota == 0 || period == 0 {
                continue;
            }
            let Some(usage) = stat(&field("cpu.stat"), "usage_usec") else {
                continue;
            };
            let now = Instant::now();
            if let Some((last, at)) = self.cpu.insert(dir, (usage, now)) {
                let duration = now.duration_since(at).as_micros().max(1);
                let pct = 100. * usage.saturating_sub(last) as f64 * period as f64
                    / (duration as f64 * quota as f64);
                s.cpu_pct = s.cpu_pct.max(pct.min(100.) as f32);
            }
        }
        pressure = pressure.max(if s.mem_stall >= 5. {
            2
        } else if s.mem_stall >= 1. {
            1
        } else {
            0
        });
        (s, pressure)
    }
}

#[test]
fn linux_pressure_formats() {
    assert_eq!(stat("usage_usec 132\nuser_usec 2", "usage_usec"), Some(132));
    assert_eq!(stat("inactive_file 77\nfile 33", "file"), Some(33));
    assert_eq!(
        psi("some avg10=2.1 avg60=0\nfull avg10=0.5 total=23", "full"),
        0.5
    );
    assert_eq!(ancestors("0::/user.slice/x.scope").len(), 3);
    assert_eq!(
        ancestors("0::/../../tmp"),
        vec![PathBuf::from("/sys/fs/cgroup")]
    );
    assert_eq!(ancestors("0::/").len(), 1);
}
