//! Context window usage of a running task (HOME-56): `fleet-agent`'s `GET /v1/tasks` reports it
//! per task ([`TaskContext`]); [`view`] turns it into a meter, a sparkline of the run and the
//! agent's direct-handoff threshold for the machine page, the agents list and the live activity
//! dialog (`_context.html`; the dialog builds the same markup in `portal.js` from the JSON).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::RunningTask;
use crate::machine_stats::{H, sparkline};

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ContextPoint {
    #[serde(default)]
    pub t: f64,
    #[serde(default)]
    pub used: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct TaskContext {
    #[serde(default)]
    pub used: u64,
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub compactions: u32,
    #[serde(default)]
    pub history: Vec<ContextPoint>,
}

/// What the templates (and the live dialog's JSON) show.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ContextView {
    /// `84k / 200k` (or `84k` without a known window).
    pub value: String,
    pub percent: Option<u64>,
    /// `""`, `meter-high` (≥ 70 %), `meter-full` (≥ 90 %).
    pub level: &'static str,
    /// Sparkline paths in the `machine_stats` coordinate space (empty below two points).
    pub line: String,
    pub area: String,
    /// y of the handoff threshold line, empty when it is outside the chart.
    pub threshold_y: String,
    /// `handoff threshold 150k · compacted 1×`.
    pub note: String,
}

/// `950`, `12.3k`, `84k`, `1.2M`.
pub fn tokens(n: u64) -> String {
    let f = n as f64;
    if n < 1000 {
        n.to_string()
    } else if n < 10_000 {
        format!("{:.1}k", f / 1000.0)
    } else if n < 1_000_000 {
        format!("{:.0}k", f / 1000.0)
    } else {
        let s = format!("{:.1}", f / 1_000_000.0);
        format!("{}M", s.trim_end_matches(".0"))
    }
}

/// The view of a task's context; `threshold` = the agent's direct-handoff threshold in tokens.
pub fn view(c: &TaskContext, threshold: Option<u64>) -> ContextView {
    let window = c.window.filter(|w| *w > 0);
    let percent = window.map(|w| ((c.used as f64 * 100.0 / w as f64).round() as u64).min(100));
    let level = match percent {
        Some(p) if p >= 90 => "meter-full",
        Some(p) if p >= 70 => "meter-high",
        _ => "",
    };
    let values: Vec<Option<f64>> = c.history.iter().map(|p| Some(p.used as f64)).collect();
    let peak = c
        .history
        .iter()
        .map(|p| p.used)
        .max()
        .unwrap_or(c.used)
        .max(c.used);
    let max = window
        .unwrap_or_else(|| ((peak as f64 * 1.15) as u64).max(threshold.unwrap_or(0)))
        .max(1) as f64;
    let (line, area) = sparkline(&values, max);
    let threshold_y = match threshold {
        Some(t) if !line.is_empty() && (t as f64) <= max => {
            format!("{:.1}", H - 1.0 - (H - 2.0) * (t as f64 / max))
        }
        _ => String::new(),
    };
    let mut note = vec![];
    if let Some(t) = threshold {
        note.push(format!("handoff threshold {}", tokens(t)));
    }
    if c.compactions > 0 {
        note.push(format!("compacted {}×", c.compactions));
    }
    ContextView {
        value: match window {
            Some(w) => format!("{} / {}", tokens(c.used), tokens(w)),
            None => tokens(c.used),
        },
        percent,
        level,
        line,
        area,
        threshold_y,
        note: note.join(" · "),
    }
}

/// The direct-handoff threshold of an agent: its own field in the agents map, else the
/// installation default.
pub fn threshold_of(stored: &BTreeMap<String, Value>, agent: &str, default: u64) -> Option<u64> {
    crate::agents::handoff_threshold_of(stored, agent)
        .parse()
        .ok()
        .or(Some(default))
        .filter(|t| *t > 0)
}

/// The context view of `task` on its machine, if fleet-agent reports one.
pub fn of_task(task: &RunningTask, threshold: Option<u64>) -> Option<ContextView> {
    task.context.as_ref().map(|c| view(c, threshold))
}

/// Timeout of the `/v1/tasks` lookups behind lists (an unreachable machine must not stall a page).
pub const LOOKUP: Duration = Duration::from_secs(3);

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(used: u64, window: Option<u64>, history: &[u64]) -> TaskContext {
        TaskContext {
            used,
            window,
            history: history
                .iter()
                .enumerate()
                .map(|(i, u)| ContextPoint {
                    t: i as f64,
                    used: *u,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn token_labels() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_345), "12k");
        assert_eq!(tokens(1_234), "1.2k");
        assert_eq!(tokens(200_000), "200k");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(1_500_000), "1.5M");
    }

    #[test]
    fn meter_levels_threshold_and_notes() {
        let v = view(
            &ctx(84_000, Some(200_000), &[10_000, 84_000]),
            Some(150_000),
        );
        assert_eq!(v.value, "84k / 200k");
        assert_eq!((v.percent, v.level), (Some(42), ""));
        assert!(v.line.starts_with('M'), "{v:?}");
        assert_eq!(v.threshold_y, format!("{:.1}", H - 1.0 - (H - 2.0) * 0.75));
        assert_eq!(v.note, "handoff threshold 150k");
        assert_eq!(
            view(&ctx(150_000, Some(200_000), &[]), None).level,
            "meter-high"
        );
        let full = view(
            &TaskContext {
                compactions: 2,
                ..ctx(190_000, Some(200_000), &[1])
            },
            None,
        );
        assert_eq!(
            (full.level, full.note.as_str()),
            ("meter-full", "compacted 2×")
        );
        // unknown window: absolute value only, the chart scales to the run (and the threshold)
        let v = view(&ctx(30_000, None, &[10_000, 30_000]), Some(150_000));
        assert_eq!((v.value.as_str(), v.percent), ("30k", None));
        assert!(!v.threshold_y.is_empty());
        // a threshold above the window is not drawn
        assert!(
            view(&ctx(1, Some(100_000), &[1, 1]), Some(150_000))
                .threshold_y
                .is_empty()
        );
    }

    #[test]
    fn threshold_from_agent_or_default() {
        let mut st = BTreeMap::new();
        assert_eq!(threshold_of(&st, "ag", 150_000), Some(150_000));
        crate::agents::set_handoff_threshold(&mut st, "ag", "90000").unwrap();
        assert_eq!(threshold_of(&st, "ag", 150_000), Some(90_000));
        assert_eq!(threshold_of(&BTreeMap::new(), "ag", 0), None);
    }
}
