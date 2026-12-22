//! Resource usage of the machine for the portal's usage charts (`GET /v1/stats`, HOME-43).
//!
//! A background task samples `/proc` every `FLEET_AGENT_STATS_SECONDS` (5 s) and keeps the last
//! `FLEET_AGENT_STATS_HISTORY` points (180, 15 min) in memory — the same counters as the web UI
//! sampler of `multica-agent-runtime` (`webui/system_stats.py`):
//!
//! - CPU and memory: `/proc/stat`, `/proc/meminfo`, `/proc/loadavg` — inside the Kata VM that is
//!   the machine's VM (sized from the machine profile), otherwise the node
//! - processes: every process visible in this PID namespace with CPU time and RSS
//! - network: `/proc/net/dev` without `lo` (the pod's network namespace)
//!
//! The history lives only in fleet-agent's memory: a restart starts empty charts. The newest
//! per-process view (CPU over the last interval, RSS, parent, command line) also backs
//! `GET /v1/tasks` ([`crate::tasks`]).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use serde::Serialize;

use crate::AgentState;

/// One point of the charts.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Point {
    /// Unix seconds.
    pub t: f64,
    /// Busy percent of all CPUs.
    pub cpu_percent: Option<f64>,
    pub mem_used: Option<u64>,
    /// Cores used by all processes together.
    pub procs_cores: f64,
    pub procs_rss: u64,
    /// Bytes per second, all interfaces but `lo`.
    pub rx_rate: f64,
    pub tx_rate: f64,
}

/// Current values (the newest point plus totals that are not charted).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Latest {
    pub cpus: usize,
    pub load: Option<[f64; 3]>,
    pub mem_total: Option<u64>,
    pub process_count: usize,
    pub rx_total: u64,
    pub tx_total: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Stats {
    pub interval_seconds: f64,
    pub latest: Latest,
    pub history: Vec<Point>,
}

/// One process of the newest sample.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Proc {
    pub ppid: u32,
    pub comm: String,
    /// Percent of one core over the last interval.
    pub cpu: f64,
    pub rss: u64,
    /// Unix seconds.
    pub started_at: f64,
    pub argv: Vec<String>,
}

/// Counters of the previous sample; rates are differences to it.
struct Prev {
    at: Instant,
    cpu: Option<(u64, u64)>,
    net: (u64, u64),
    /// (pid, start time) → CPU ticks, so a reused pid is not mistaken for the old process.
    ticks: HashMap<(u32, u64), u64>,
}

pub struct Sampler {
    pub interval: Duration,
    capacity: usize,
    inner: Mutex<(Latest, VecDeque<Point>)>,
    prev: Mutex<Option<Prev>>,
    /// Processes of the newest sample (CPU known once there was a sample before it).
    procs: Mutex<(bool, HashMap<u32, Proc>)>,
    /// Command lines by (pid, start time): read once per process.
    argv: Mutex<HashMap<(u32, u64), Vec<String>>>,
    proc_root: std::path::PathBuf,
    clk_tck: f64,
    page_size: u64,
}

impl Sampler {
    pub fn new(interval: Duration, capacity: usize) -> Self {
        Self::with_root(interval, capacity, "/proc")
    }

    /// A sampler reading another `/proc` (tests).
    pub fn with_root(
        interval: Duration,
        capacity: usize,
        proc_root: impl Into<std::path::PathBuf>,
    ) -> Self {
        // SAFETY: sysconf only reads system configuration.
        let (clk, page) = unsafe {
            (
                libc::sysconf(libc::_SC_CLK_TCK),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        Self {
            interval: interval.max(Duration::from_millis(500)),
            capacity: capacity.max(2),
            inner: Mutex::new((Latest::default(), VecDeque::new())),
            prev: Mutex::new(None),
            procs: Mutex::new((false, HashMap::new())),
            argv: Mutex::new(HashMap::new()),
            proc_root: proc_root.into(),
            clk_tck: if clk > 0 { clk as f64 } else { 100.0 },
            page_size: if page > 0 { page as u64 } else { 4096 },
        }
    }

    fn read(&self, rel: &str) -> String {
        let path = self.proc_root.join(rel);
        match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "reading /proc sample failed");
                String::new()
            }
        }
    }

    pub fn proc_root(&self) -> &std::path::Path {
        &self.proc_root
    }

    /// Processes of the newest sample; `None` before two samples (no CPU yet).
    pub fn processes(&self) -> Option<HashMap<u32, Proc>> {
        let p = self.procs.lock().expect("stats lock");
        p.0.then(|| p.1.clone())
    }

    /// Takes one sample. The first one only records counters; later ones add a point.
    pub fn sample(&self) {
        let now = Instant::now();
        let cpu = parse_cpu_ticks(&self.read("stat"));
        let mem = parse_meminfo(&self.read("meminfo"));
        let net = parse_net_dev(&self.read("net/dev"));
        let load = parse_loadavg(&self.read("loadavg"));
        let btime = parse_btime(&self.read("stat"));
        let mut ticks = HashMap::new();
        let mut rss = 0u64;
        let mut stats: Vec<(u32, PidStat)> = vec![];
        if let Ok(dir) = std::fs::read_dir(&self.proc_root) {
            for entry in dir.flatten() {
                let name = entry.file_name();
                let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                    continue;
                };
                let raw = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
                if let Some(p) = parse_pid_stat(&raw) {
                    ticks.insert((pid, p.start), p.ticks);
                    rss += p.rss_pages * self.page_size;
                    stats.push((pid, p));
                }
            }
        }
        let mut prev = self.prev.lock().expect("stats lock");
        let elapsed = prev
            .as_ref()
            .map(|pr| now.duration_since(pr.at).as_secs_f64())
            .unwrap_or(0.0);
        let mut argv = self.argv.lock().expect("stats lock");
        argv.retain(|k, _| ticks.contains_key(k));
        let procs: HashMap<u32, Proc> = stats
            .into_iter()
            .map(|(pid, p)| {
                let before = prev
                    .as_ref()
                    .and_then(|pr| pr.ticks.get(&(pid, p.start)).copied());
                let cpu = match before {
                    Some(b) if elapsed > 0.0 => {
                        100.0 * p.ticks.saturating_sub(b) as f64 / self.clk_tck / elapsed
                    }
                    _ => 0.0,
                };
                let args = argv
                    .entry((pid, p.start))
                    .or_insert_with(|| {
                        let raw = std::fs::read(self.proc_root.join(format!("{pid}/cmdline")))
                            .unwrap_or_default();
                        raw.split(|b| *b == 0)
                            .filter(|a| !a.is_empty())
                            .map(|a| String::from_utf8_lossy(a).into_owned())
                            .collect()
                    })
                    .clone();
                (
                    pid,
                    Proc {
                        ppid: p.ppid,
                        comm: p.comm,
                        cpu,
                        rss: p.rss_pages * self.page_size,
                        started_at: btime + p.start as f64 / self.clk_tck,
                        argv: args,
                    },
                )
            })
            .collect();
        drop(argv);
        *self.procs.lock().expect("stats lock") = (prev.is_some() && elapsed > 0.0, procs);
        let point = prev.as_ref().and_then(|pr| {
            let elapsed = now.duration_since(pr.at).as_secs_f64();
            if elapsed <= 0.0 {
                return None;
            }
            let cpu_percent = match (cpu, pr.cpu) {
                (Some((total, idle)), Some((ptotal, pidle))) if total > ptotal => {
                    let busy = (total - ptotal).saturating_sub(idle.saturating_sub(pidle));
                    Some((100.0 * busy as f64 / (total - ptotal) as f64).clamp(0.0, 100.0))
                }
                _ => None,
            };
            let used_ticks: u64 = ticks
                .iter()
                .filter_map(|(k, t)| pr.ticks.get(k).map(|before| t.saturating_sub(*before)))
                .sum();
            Some(Point {
                t: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or_default(),
                cpu_percent,
                mem_used: mem.used(),
                procs_cores: used_ticks as f64 / self.clk_tck / elapsed,
                procs_rss: rss,
                rx_rate: net.0.saturating_sub(pr.net.0) as f64 / elapsed,
                tx_rate: net.1.saturating_sub(pr.net.1) as f64 / elapsed,
            })
        });
        let latest = Latest {
            cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            load,
            mem_total: mem.total,
            process_count: ticks.len(),
            rx_total: net.0,
            tx_total: net.1,
        };
        *prev = Some(Prev {
            at: now,
            cpu,
            net,
            ticks,
        });
        drop(prev);
        let mut inner = self.inner.lock().expect("stats lock");
        inner.0 = latest;
        if let Some(p) = point {
            if inner.1.len() >= self.capacity {
                inner.1.pop_front();
            }
            inner.1.push_back(p);
        }
    }

    pub fn snapshot(&self) -> Stats {
        let inner = self.inner.lock().expect("stats lock");
        Stats {
            interval_seconds: self.interval.as_secs_f64(),
            latest: inner.0.clone(),
            history: inner.1.iter().cloned().collect(),
        }
    }

    /// Samples forever in the background (blocking `/proc` reads off the async workers).
    pub fn spawn(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(self.interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let s = self.clone();
                if let Err(e) = tokio::task::spawn_blocking(move || s.sample()).await {
                    tracing::warn!(error = %e, "stats sampler worker failed");
                }
            }
        });
    }
}

/// `GET /v1/stats`: current values and the chart history. Empty until the sampler runs.
pub async fn stats(State(st): State<Arc<AgentState>>) -> Json<Stats> {
    Json(match &st.stats {
        Some(s) => s.snapshot(),
        None => Stats::default(),
    })
}

/// (total, idle incl. iowait) ticks from the `cpu` line of `/proc/stat`.
pub fn parse_cpu_ticks(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|f| f.parse().ok())
        .collect();
    if v.len() < 4 {
        return None;
    }
    // guest and guest_nice (9, 10) are already counted in user and nice
    let total: u64 = v.iter().take(8).sum();
    let idle = v[3] + v.get(4).copied().unwrap_or(0);
    Some((total, idle))
}

#[derive(Debug, Default, PartialEq)]
pub struct MemInfo {
    pub total: Option<u64>,
    pub available: Option<u64>,
}

impl MemInfo {
    pub fn used(&self) -> Option<u64> {
        Some(self.total?.saturating_sub(self.available?))
    }
}

/// `MemTotal` and `MemAvailable` (bytes) from `/proc/meminfo`.
pub fn parse_meminfo(text: &str) -> MemInfo {
    let mut m = MemInfo::default();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let (Some(key), Some(kb)) = (f.next(), f.next().and_then(|v| v.parse::<u64>().ok())) else {
            continue;
        };
        match key {
            "MemTotal:" => m.total = Some(kb * 1024),
            "MemAvailable:" => m.available = Some(kb * 1024),
            _ => {}
        }
    }
    m
}

/// Received and transmitted bytes of all interfaces but `lo`.
pub fn parse_net_dev(text: &str) -> (u64, u64) {
    text.lines()
        .skip(2)
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            if name.trim() == "lo" {
                return None;
            }
            let f: Vec<&str> = rest.split_whitespace().collect();
            Some((
                f.first()?.parse::<u64>().ok()?,
                f.get(8)?.parse::<u64>().ok()?,
            ))
        })
        .fold((0, 0), |(r, t), (a, b)| (r + a, t + b))
}

/// Boot time (Unix seconds) from the `btime` line of `/proc/stat`.
pub fn parse_btime(stat: &str) -> f64 {
    stat.lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}

pub fn parse_loadavg(text: &str) -> Option<[f64; 3]> {
    let mut f = text.split_whitespace().map(|v| v.parse::<f64>().ok());
    Some([f.next()??, f.next()??, f.next()??])
}

#[derive(Debug, PartialEq)]
pub struct PidStat {
    pub comm: String,
    pub ppid: u32,
    /// utime + stime
    pub ticks: u64,
    /// Start time after boot (ticks): with the pid, identifies a process.
    pub start: u64,
    pub rss_pages: u64,
}

/// `/proc/<pid>/stat`; the command name may contain spaces and parentheses.
pub fn parse_pid_stat(raw: &str) -> Option<PidStat> {
    let (head, tail) = raw.rsplit_once(')')?;
    let comm = head.split_once('(').map(|(_, c)| c).unwrap_or_default();
    let f: Vec<&str> = tail.split_whitespace().collect();
    let n = |i: usize| f.get(i)?.parse::<u64>().ok();
    Some(PidStat {
        comm: comm.to_string(),
        ppid: n(1)? as u32,
        ticks: n(11)? + n(12)?,
        start: n(19)?,
        rss_pages: n(21)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_files() {
        let stat = "cpu  100 5 50 800 20 1 2 3 0 0\ncpu0 1 2 3 4\nbtime 1\n";
        assert_eq!(parse_cpu_ticks(stat), Some((981, 820)));
        let mem = parse_meminfo("MemTotal:  1000 kB\nMemFree: 10 kB\nMemAvailable:  250 kB\n");
        assert_eq!(mem.used(), Some(750 * 1024));
        let net = "Inter-|   Receive\n face |bytes\n    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n  eth0: 100 1 0 0 0 0 0 0 40 1 0 0 0 0 0 0\n  eth1: 5 1 0 0 0 0 0 0 2 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(net), (105, 42));
        assert_eq!(
            parse_loadavg("7.74 7.70 5.94 3/900 1234\n"),
            Some([7.74, 7.70, 5.94])
        );
        let pid = "42 (my (odd) cmd) S 1 42 42 0 -1 4194560 100 0 0 0 30 12 0 0 20 0 3 0 5000 1000000 256 18446744073709551615";
        assert_eq!(
            parse_pid_stat(pid),
            Some(PidStat {
                comm: "my (odd) cmd".into(),
                ppid: 1,
                ticks: 42,
                start: 5000,
                rss_pages: 256
            })
        );
    }

    fn write_proc(root: &std::path::Path, cpu: (u64, u64), rx: u64, pid_ticks: u64) {
        std::fs::create_dir_all(root.join("net")).unwrap();
        std::fs::create_dir_all(root.join("7")).unwrap();
        std::fs::write(
            root.join("stat"),
            format!("cpu  {} 0 0 {} 0 0 0 0 0 0\n", cpu.0, cpu.1),
        )
        .unwrap();
        std::fs::write(
            root.join("meminfo"),
            "MemTotal: 2048 kB\nMemAvailable: 1024 kB\n",
        )
        .unwrap();
        std::fs::write(root.join("loadavg"), "1.00 0.50 0.25 1/10 7\n").unwrap();
        std::fs::write(
            root.join("net/dev"),
            format!("h\nh\n  eth0: {rx} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("7/stat"),
            format!("7 (sh) S 1 7 7 0 -1 0 0 0 0 0 {pid_ticks} 0 0 0 20 0 1 0 99 0 10 0"),
        )
        .unwrap();
    }

    #[test]
    fn samples_rates_into_a_bounded_history() {
        let dir = tempfile::tempdir().unwrap();
        let s = Sampler::with_root(Duration::from_secs(5), 2, dir.path());
        write_proc(dir.path(), (100, 100), 0, 0);
        s.sample();
        assert!(
            s.snapshot().history.is_empty(),
            "first sample is a baseline"
        );
        for i in 1..=3u64 {
            std::thread::sleep(Duration::from_millis(20));
            // each round: 100 busy + 100 idle ticks → 50 %
            write_proc(dir.path(), (100 + 100 * i, 100 + 100 * i), 1000 * i, 10 * i);
            s.sample();
        }
        let snap = s.snapshot();
        assert_eq!(snap.history.len(), 2, "capacity bounds the history");
        let p = snap.history.last().unwrap();
        assert_eq!(p.cpu_percent, Some(50.0));
        assert_eq!(p.mem_used, Some(1024 * 1024));
        assert!(p.rx_rate > 0.0 && p.procs_cores > 0.0);
        assert_eq!(snap.latest.mem_total, Some(2048 * 1024));
        assert_eq!(snap.latest.process_count, 1);
        assert_eq!(snap.latest.rx_total, 3000);
        assert_eq!(snap.latest.load, Some([1.0, 0.5, 0.25]));
        let procs = s.processes().unwrap();
        let sh = &procs[&7];
        assert_eq!((sh.comm.as_str(), sh.ppid), ("sh", 1));
        assert!(sh.cpu > 0.0);
    }
}
