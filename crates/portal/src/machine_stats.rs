//! Usage charts of a machine (HOME-43): CPU, memory, processes and network from fleet-agent's
//! `GET /v1/stats`, drawn as inline SVG sparklines (no chart library, no inline styles for CSP).

use serde::Deserialize;

use crate::agent::human;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Point {
    #[serde(default)]
    pub t: f64,
    #[serde(default)]
    pub cpu_percent: Option<f64>,
    #[serde(default)]
    pub mem_used: Option<u64>,
    #[serde(default)]
    pub procs_cores: f64,
    #[serde(default)]
    pub procs_rss: u64,
    #[serde(default)]
    pub rx_rate: f64,
    #[serde(default)]
    pub tx_rate: f64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Latest {
    #[serde(default)]
    pub cpus: usize,
    #[serde(default)]
    pub load: Option<[f64; 3]>,
    #[serde(default)]
    pub mem_total: Option<u64>,
    #[serde(default)]
    pub process_count: usize,
    #[serde(default)]
    pub rx_total: u64,
    #[serde(default)]
    pub tx_total: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Stats {
    #[serde(default)]
    pub interval_seconds: f64,
    #[serde(default)]
    pub latest: Latest,
    #[serde(default)]
    pub history: Vec<Point>,
}

/// One chart tile: big current value, a line below it and the sparkline paths.
#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub label: &'static str,
    pub value: String,
    pub sub: String,
    /// SVG path of the line (`viewBox 0 0 W H`), empty without data.
    pub line: String,
    /// The same line closed to the bottom, for the filled area.
    pub area: String,
}

pub const W: f64 = 200.0;
pub const H: f64 = 40.0;

/// SVG paths (line, area) of `values` scaled to `0..=max`; `None` values break the line.
pub fn sparkline(values: &[Option<f64>], max: f64) -> (String, String) {
    let n = values.len();
    if n < 2 || max <= 0.0 {
        return (String::new(), String::new());
    }
    let x = |i: usize| W * i as f64 / (n - 1) as f64;
    // keep a hair of the stroke visible at 0 and at the top
    let y = |v: f64| H - 1.0 - (H - 2.0) * (v / max).clamp(0.0, 1.0);
    let mut line = String::new();
    let mut area = String::new();
    let mut run: Vec<(f64, f64)> = Vec::new();
    let mut flush = |run: &mut Vec<(f64, f64)>| {
        if run.len() >= 2 {
            for (k, (px, py)) in run.iter().enumerate() {
                line.push_str(&format!(
                    "{}{px:.1},{py:.1}",
                    if k == 0 { "M" } else { "L" }
                ));
            }
            let (x0, _) = run[0];
            let (x1, _) = run[run.len() - 1];
            area.push_str(&format!("M{x0:.1},{H:.1}"));
            for (px, py) in run.iter() {
                area.push_str(&format!("L{px:.1},{py:.1}"));
            }
            area.push_str(&format!("L{x1:.1},{H:.1}Z"));
        }
        run.clear();
    };
    for (i, v) in values.iter().enumerate() {
        match v {
            Some(v) if v.is_finite() => run.push((x(i), y(*v))),
            _ => flush(&mut run),
        }
    }
    flush(&mut run);
    (line, area)
}

/// The auto-scaled top of a chart: the highest value plus headroom, at least `floor`.
fn top(values: &[Option<f64>], floor: f64) -> f64 {
    let m = values.iter().flatten().cloned().fold(0.0_f64, f64::max);
    (m * 1.15).max(floor)
}

fn tile(label: &'static str, value: String, sub: String, values: &[Option<f64>], max: f64) -> Tile {
    let (line, area) = sparkline(values, max);
    Tile {
        label,
        value,
        sub,
        line,
        area,
    }
}

fn rate(bytes_per_second: f64) -> String {
    format!("{}/s", human(&(bytes_per_second.max(0.0).round() as u64)))
}

/// The four tiles of the machine page: CPU, memory, processes, network in.
pub fn tiles(s: &Stats) -> Vec<Tile> {
    let h = &s.history;
    let last = h.last();
    let l = &s.latest;
    let dash = || "–".to_string();

    let cpu: Vec<Option<f64>> = h.iter().map(|p| p.cpu_percent).collect();
    let mut cpu_sub = if l.cpus == 1 {
        "1 CPU".to_string()
    } else {
        format!("{} CPUs", l.cpus)
    };
    if let Some([a, b, c]) = l.load {
        cpu_sub.push_str(&format!(" · load {a:.2} {b:.2} {c:.2}"));
    }

    let mem: Vec<Option<f64>> = h.iter().map(|p| p.mem_used.map(|v| v as f64)).collect();
    let mem_max = l
        .mem_total
        .map(|t| t as f64)
        .unwrap_or_else(|| top(&mem, 1.0));

    let procs: Vec<Option<f64>> = h.iter().map(|p| Some(p.procs_cores)).collect();
    let rx: Vec<Option<f64>> = h.iter().map(|p| Some(p.rx_rate)).collect();

    vec![
        tile(
            "CPU",
            last.and_then(|p| p.cpu_percent)
                .map(|v| format!("{v:.0}%"))
                .unwrap_or_else(dash),
            cpu_sub,
            &cpu,
            100.0,
        ),
        tile(
            "Memory",
            last.and_then(|p| p.mem_used)
                .map(|v| human(&v))
                .unwrap_or_else(dash),
            l.mem_total
                .map(|t| format!("of {}", human(&t)))
                .unwrap_or_default(),
            &mem,
            mem_max,
        ),
        tile(
            "Processes",
            last.map(|p| format!("{:.2} cores", p.procs_cores))
                .unwrap_or_else(dash),
            format!(
                "{} processes{}",
                l.process_count,
                last.map(|p| format!(" · {} RSS", human(&p.procs_rss)))
                    .unwrap_or_default()
            ),
            &procs,
            top(&procs, 0.1),
        ),
        tile(
            "Network in",
            last.map(|p| rate(p.rx_rate)).unwrap_or_else(dash),
            format!(
                "{}{} received",
                last.map(|p| format!("out {} · ", rate(p.tx_rate)))
                    .unwrap_or_default(),
                human(&l.rx_total)
            ),
            &rx,
            top(&rx, 1024.0),
        ),
    ]
}

/// `Last 15 min, sampled every 5 s` for the chart caption.
pub fn window(s: &Stats) -> String {
    let span = match (s.history.first(), s.history.last()) {
        (Some(a), Some(b)) => b.t - a.t,
        _ => 0.0,
    };
    format!(
        "Last {}, sampled every {} on the machine.",
        crate::usage::duration(span),
        crate::usage::duration(s.interval_seconds)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparkline_scales_and_breaks_on_gaps() {
        let (line, area) = sparkline(&[Some(0.0), Some(100.0)], 100.0);
        assert_eq!(line, "M0.0,39.0L200.0,1.0");
        assert_eq!(area, "M0.0,40.0L0.0,39.0L200.0,1.0L200.0,40.0Z");
        let (line, _) = sparkline(&[Some(1.0), Some(1.0), None, Some(2.0), Some(2.0)], 2.0);
        assert_eq!(line.matches('M').count(), 2, "{line}");
        assert_eq!(sparkline(&[Some(1.0)], 1.0), (String::new(), String::new()));
        // values above max are clamped into the box
        let (line, _) = sparkline(&[Some(5.0), Some(5.0)], 1.0);
        assert_eq!(line, "M0.0,1.0L200.0,1.0");
    }

    #[test]
    fn tiles_show_current_values() {
        let s: Stats = serde_json::from_value(serde_json::json!({
            "interval_seconds": 5.0,
            "latest": {"cpus": 6, "load": [7.74, 7.7, 5.94], "mem_total": 13958643712u64,
                       "process_count": 90, "rx_total": 732954624u64, "tx_total": 1},
            "history": [
                {"t": 0.0, "cpu_percent": 60.0, "mem_used": 1, "procs_cores": 3.0, "procs_rss": 1, "rx_rate": 10.0, "tx_rate": 1.0},
                {"t": 900.0, "cpu_percent": 68.2, "mem_used": 10200547328u64, "procs_cores": 3.512,
                 "procs_rss": 10630044057u64, "rx_rate": 220.0, "tx_rate": 381.0}
            ]
        }))
        .unwrap();
        let t = tiles(&s);
        let v: Vec<(&str, &str, &str)> = t
            .iter()
            .map(|t| (t.label, t.value.as_str(), t.sub.as_str()))
            .collect();
        assert_eq!(
            v,
            [
                ("CPU", "68%", "6 CPUs · load 7.74 7.70 5.94"),
                ("Memory", "9.5 GiB", "of 13.0 GiB"),
                ("Processes", "3.51 cores", "90 processes · 9.9 GiB RSS"),
                ("Network in", "220 B/s", "out 381 B/s · 699.0 MiB received"),
            ]
        );
        assert!(t.iter().all(|t| t.line.starts_with('M')));
        assert_eq!(window(&s), "Last 15m, sampled every 5s on the machine.");
    }

    #[test]
    fn empty_stats_show_dashes() {
        let t = tiles(&Stats::default());
        assert!(t.iter().all(|t| t.value == "–" && t.line.is_empty()));
    }
}
