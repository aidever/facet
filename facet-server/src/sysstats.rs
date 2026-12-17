/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Machine and browser load for clients (control `stats` / `history`): a
//! thread samples `/proc` every second and keeps the last ten minutes.
//! In a container with a memory limit (cgroup v2), memory is the
//! container's.

mod workload;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::browsers::Browsers;

const EVERY: Duration = Duration::from_secs(1);
const KEEP: usize = 600;

#[derive(Clone, Copy, Default)]
pub struct Sample {
    /// Unix time, ms.
    pub t: u64,
    /// Whole machine, 0..100.
    pub cpu: f32,
    /// All browsers' processes, in % of the whole machine.
    pub browser_cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub browser_rss: u64,
    /// Bytes per second over all interfaces but loopback.
    pub net_rx: u64,
    pub net_tx: u64,
}

impl Sample {
    pub fn to_json(&self) -> Value {
        json!({
            "t": self.t, "cpu": self.cpu, "browser_cpu": self.browser_cpu,
            "mem_used": self.mem_used, "mem_total": self.mem_total, "browser_rss": self.browser_rss,
            "net_rx": self.net_rx, "net_tx": self.net_tx,
        })
    }
}

pub struct Stats {
    history: Mutex<VecDeque<Sample>>,
    /// Latest (cpu %, rss) per browser, by profile id.
    per_browser: Mutex<HashMap<String, (f32, u64)>>,
    pub cores: usize,
    pub cpu_model: String,
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub disk_path: PathBuf,
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// (busy, total) jiffies of all CPUs.
fn cpu_times() -> (u64, u64) {
    let stat = read("/proc/stat");
    let Some(line) = stat.lines().next() else { return (0, 0) };
    let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 4 {
        return (0, 0);
    }
    let total: u64 = v.iter().take(8).sum();
    let idle = v[3] + v.get(4).copied().unwrap_or(0);
    (total - idle, total)
}

/// (used, total) bytes: the cgroup's when it is limited, else the machine's.
fn memory() -> (u64, u64) {
    let info = read("/proc/meminfo");
    let field = |name: &str| -> u64 {
        info.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let (total, avail) = (field("MemTotal:"), field("MemAvailable:"));
    if crate::workspace::enabled() {
        // The workspace sampler examines host and parent limits separately.
        return (total.saturating_sub(avail),total);
    }
    let max = read("/sys/fs/cgroup/memory.max");
    if let Ok(limit) = max.trim().parse::<u64>() {
        if limit < total {
            let current: u64 = read("/sys/fs/cgroup/memory.current").trim().parse().unwrap_or(0);
            // Page cache counts in memory.current but is reclaimable.
            let file: u64 = read("/sys/fs/cgroup/memory.stat")
                .lines()
                .find_map(|l| l.strip_prefix("inactive_file ")?.trim().parse().ok())
                .unwrap_or(0);
            return (current.saturating_sub(file), limit);
        }
    }
    (total.saturating_sub(avail), total)
}

pub(crate) fn pressure_level(previous:u8,used:u64,total:u64)->u8 {
    if total==0 {return previous;}
    match used.saturating_mul(100)/total {
        90.. =>2,
        85..=89 if previous==2=>2,
        80..=89=>1,
        75..=79 if previous>0=>1,
        _=>0,
    }
}

fn net_bytes() -> (u64, u64) {
    let mut rx = 0;
    let mut tx = 0;
    for line in read("/proc/net/dev").lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        if name.trim() == "lo" {
            continue;
        }
        let v: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if v.len() >= 9 {
            rx += v[0];
            tx += v[8];
        }
    }
    (rx, tx)
}

/// Parent and (cpu jiffies, rss bytes) of every process.
struct Procs {
    parent: HashMap<u32, u32>,
    usage: HashMap<u32, (u64, u64)>,
}

fn procs() -> Procs {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let mut parent: HashMap<u32, u32> = HashMap::new();
    let mut usage: HashMap<u32, (u64, u64)> = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return Procs { parent, usage } };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let stat = read(&format!("/proc/{pid}/stat"));
        // The command name is in parentheses and may contain spaces.
        let Some(after) = stat.rfind(')').map(|i| &stat[i + 2..]) else { continue };
        let f: Vec<&str> = after.split_whitespace().collect();
        if f.len() < 22 {
            continue;
        }
        let ppid = f[1].parse().unwrap_or(0);
        let jiffies = f[11].parse::<u64>().unwrap_or(0) + f[12].parse::<u64>().unwrap_or(0);
        let rss = f[21].parse::<u64>().unwrap_or(0) * page;
        parent.insert(pid, ppid);
        usage.insert(pid, (jiffies, rss));
    }
    Procs { parent, usage }
}

/// (cpu jiffies, rss bytes) of `root` and all its descendants.
fn tree(p: &Procs, root: u32) -> (u64, u64) {
    let (parent, usage) = (&p.parent, &p.usage);
    let mut total = (0, 0);
    for (&pid, &(j, r)) in usage {
        let mut p = pid;
        for _ in 0..64 {
            if p == root {
                total.0 += j;
                total.1 += r;
                break;
            }
            match parent.get(&p) {
                Some(&pp) if pp != 0 => p = pp,
                _ => break,
            }
        }
    }
    total
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Stats {
    pub fn start(browsers: Arc<Browsers>, disk_path: &Path) -> Arc<Stats> {
        let cpuinfo = read("/proc/cpuinfo");
        let cpu_model = cpuinfo
            .lines()
            .find_map(|l| l.strip_prefix("model name")?.split_once(':').map(|x| x.1.trim().to_string()))
            .unwrap_or_default();
        let os = read("/etc/os-release")
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string()))
            .unwrap_or_else(|| "Linux".into());
        let stats = Arc::new(Stats {
            history: Mutex::new(VecDeque::with_capacity(KEEP)),
            per_browser: Mutex::default(),
            cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
            cpu_model,
            hostname: read("/proc/sys/kernel/hostname").trim().to_string(),
            os,
            kernel: read("/proc/sys/kernel/osrelease").trim().to_string(),
            disk_path: disk_path.to_path_buf(),
        });
        let s = stats.clone();
        std::thread::Builder::new()
            .name("stats".into())
            .spawn(move || {
                let mut sampler = workload::Sampler::default();
                let mut pressure=0;
                let mut cpu_pressure=0;
                let mut cpu_average=0.0f32;
                let mut last_cpu = cpu_times();
                let mut last_net = net_bytes();
                // Browser pid -> its jiffies at the last sample.
                let mut last_browser: HashMap<u32, u64> = HashMap::new();
                loop {
                    std::thread::sleep(EVERY);
                    let cpu = cpu_times();
                    let net = net_bytes();
                    let (busy, total) = (cpu.0.saturating_sub(last_cpu.0), cpu.1.saturating_sub(last_cpu.1));
                    let mut sample = Sample {
                        t: now_ms(),
                        cpu: if total > 0 { busy as f32 * 100.0 / total as f32 } else { 0.0 },
                        net_rx: net.0.saturating_sub(last_net.0) / EVERY.as_secs().max(1),
                        net_tx: net.1.saturating_sub(last_net.1) / EVERY.as_secs().max(1),
                        ..Default::default()
                    };
                    let table = procs();
                    (sample.mem_used, sample.mem_total) = memory();
                    let mut cpu_pct = sample.cpu;
                    let mut cpu_stall = 0.0;
                    if crate::workspace::enabled() {
                        let (usage, external) = sampler.measure(&table, (sample.mem_used, sample.mem_total), sample.cpu);
                        cpu_pct = usage.cpu_pct;
                        cpu_stall = usage.cpu_stall;
                        sample.mem_total = usage.total;
                        sample.mem_used = usage.total.saturating_sub(usage.headroom);
                        let host = pressure_level(pressure, sample.mem_used, sample.mem_total);
                        pressure = crate::workspace::resources::sample(usage, external.max(host));
                        crate::workspace::set_pressure(pressure);
                    }
                    cpu_average += 0.3 * (cpu_pct - cpu_average);
                    cpu_pressure = pressure_level(cpu_pressure, cpu_average.round() as u64, 100);
                    if cpu_stall >= 75.0 {cpu_pressure = 2;}
                    else if cpu_stall >= 40.0 {cpu_pressure = cpu_pressure.max(1);}
                    let mut now_browser = HashMap::new();
                    let mut per = HashMap::new();
                    let mut active_streams = Vec::new();
                    for b in browsers.all() {
                        if crate::workspace::enabled() {
                            let idle = b.streams.try_lock().ok()
                                .map(|streams| streams.collect_streams(&mut active_streams));
                            if let Some(idle) = idle {
                                b.send_input(&json!({
                                    "t":"workspace",
                                    "policy":{"idle":idle, "pressure":pressure, "cpu":cpu_pressure,
                                              "delay_ms":crate::workspace::idle_delay(pressure.max(cpu_pressure))}
                                }));
                            }
                        }
                        let Some(pid) = b.pid() else { continue };
                        let (j, rss) = tree(&table, pid);
                        let cpu = match last_browser.get(&pid) {
                            Some(&lj) if total > 0 => (j.saturating_sub(lj) as f32 * 100.0 / total as f32).min(100.0),
                            _ => 0.0,
                        };
                        now_browser.insert(pid, j);
                        sample.browser_rss += rss;
                        sample.browser_cpu += cpu;
                        per.insert(b.config().profile_id, (cpu, rss));
                    }
                    crate::workspace_stream::rebalance(active_streams, sample.mem_total, pressure, cpu_pressure);
                    sample.browser_cpu = sample.browser_cpu.min(100.0);
                    last_browser = now_browser;
                    *s.per_browser.lock().unwrap() = per;
                    last_cpu = cpu;
                    last_net = net;
                    let mut h = s.history.lock().unwrap();
                    if h.len() >= KEEP {
                        h.pop_front();
                    }
                    h.push_back(sample);
                }
            })
            .expect("stats thread");
        stats
    }

    pub fn per_browser(&self) -> HashMap<String, (f32, u64)> {
        self.per_browser.lock().unwrap().clone()
    }

    pub fn latest(&self) -> Sample {
        self.history.lock().unwrap().back().copied().unwrap_or_default()
    }

    /// Samples newer than `since` (Unix ms), oldest first.
    pub fn history(&self, since: u64) -> Vec<Sample> {
        self.history.lock().unwrap().iter().filter(|s| s.t > since).copied().collect()
    }

    /// (used, total) bytes of the file system holding the state directory.
    pub fn disk(&self) -> (u64, u64) {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(self.disk_path.as_os_str().as_bytes()) else { return (0, 0) };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
            return (0, 0);
        }
        let total = st.f_blocks as u64 * st.f_frsize as u64;
        let free = st.f_bavail as u64 * st.f_frsize as u64;
        (total.saturating_sub(free), total)
    }

    pub fn load(&self) -> [f32; 3] {
        let l = read("/proc/loadavg");
        let v: Vec<f32> = l.split_whitespace().take(3).filter_map(|x| x.parse().ok()).collect();
        [v.first().copied().unwrap_or(0.0), v.get(1).copied().unwrap_or(0.0), v.get(2).copied().unwrap_or(0.0)]
    }

    pub fn uptime(&self) -> u64 {
        read("/proc/uptime").split_whitespace().next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_has_hysteresis() {
        let mut level=0;
        for (used,expected) in [(80,1),(78,1),(90,2),(85,2),(84,1),(74,0)] {
            level=pressure_level(level,used,100);
            assert_eq!(level,expected);
        }
        assert_eq!(pressure_level(2,0,0),2);
    }

    #[test]
    fn proc_readers() {
        let (busy, total) = cpu_times();
        assert!(total > 0 && busy <= total);
        let (used, total) = memory();
        assert!(total > 0 && used <= total, "{used} {total}");
        // This process and its threads.
        let (_, rss) = tree(&procs(), std::process::id());
        assert!(rss > 0);
    }
}
