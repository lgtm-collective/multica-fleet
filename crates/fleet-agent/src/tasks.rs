//! Running agent CLIs (`GET /v1/tasks`, HOME-51; was `tasks_cli.py` around the web UI's
//! `system_stats.agent_tasks`).
//!
//! Built from the newest sample of the [`crate::stats`] sampler, so it answers at once instead of
//! sampling `/proc` twice per request: every agent CLI (the topmost one of a process tree; a CLI
//! started by another one belongs to it) with its task and issue ids (from the task directory it
//! runs in), model (`--model` / `-m`), run time and the summed CPU and memory of its process tree.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use serde_json::Value;

use crate::AgentState;
use crate::stats::{Proc, Sampler};

const AGENT_CLIS: &[&str] = &["claude", "codex", "pi", "omp"];

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Task {
    pub pid: u32,
    pub cli: String,
    pub model: String,
    pub workspace_dir: String,
    pub task_dir: String,
    pub issue_id: String,
    pub agent_id: String,
    pub task_id: String,
    pub workspace_id: String,
    pub started_at: f64,
    pub running_seconds: f64,
    /// Percent of one core, summed over the process tree.
    pub cpu: f64,
    pub rss: u64,
    pub process_count: usize,
    /// Commands running below the CLI (`cargo`, `node`, …).
    pub children: Vec<String>,
    /// Context window usage from the CLI's session store ([`crate::context`]); absent = unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::context::Context>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Tasks {
    pub generated_at: f64,
    pub tasks: Vec<Task>,
}

fn base(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// The agent CLI a command line runs (`claude`, `node /usr/local/bin/pi`, …).
pub fn agent_cli(argv: &[String]) -> Option<&'static str> {
    let first = argv.first()?;
    if base(first) == "bwrap" {
        return None;
    }
    let mut candidates = vec![first.as_str()];
    if matches!(base(first), "node" | "bun" | "deno")
        && let Some(script) = argv.get(1)
    {
        candidates.push(script);
    }
    for c in candidates {
        let mut name = base(c);
        for suffix in [".exe", ".js", ".mjs", ".cjs"] {
            name = name.strip_suffix(suffix).unwrap_or(name);
        }
        if let Some(cli) = AGENT_CLIS.iter().find(|a| **a == name) {
            return Some(cli);
        }
        // npm installs: …/node_modules/@openai/codex/bin/codex.js, …/@anthropic-ai/claude-code/cli.js
        for (cli, needle) in [
            ("claude", "/@anthropic-ai/claude-code/"),
            ("codex", "/@openai/codex/"),
            ("pi", "/pi-coding-agent/"),
        ] {
            if c.contains(needle) {
                return Some(cli);
            }
        }
    }
    None
}

/// `<root>/<workspace dir>/<task dir>/…` → (workspace dir, task dir).
fn task_of(path: &Path, root: &Path) -> Option<(String, String)> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    let ws = parts.next().filter(|p| !p.starts_with('.'))?;
    let task = parts
        .next()
        .filter(|p| !p.starts_with('.'))
        .unwrap_or_default();
    Some((ws, task))
}

/// Value of `--model` / `-m` (`--model=<value>` included) from a CLI command line.
pub(crate) fn model_arg(argv: &[String]) -> String {
    argv.iter()
        .enumerate()
        .find_map(|(i, a)| {
            if a == "--model" || a == "-m" {
                return argv.get(i + 1).cloned();
            }
            a.strip_prefix("--model=")
                .or_else(|| a.strip_prefix("-m="))
                .map(String::from)
        })
        .unwrap_or_default()
}

fn read_json(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|r| serde_json::from_slice(&r).ok())
        .unwrap_or(Value::Null)
}

/// Running agent CLIs of a process view.
pub fn agent_tasks(
    procs: &HashMap<u32, Proc>,
    proc_root: &Path,
    workspaces_root: &Path,
    now: f64,
) -> Vec<Task> {
    let root = std::fs::canonicalize(workspaces_root).unwrap_or(workspaces_root.to_path_buf());
    let mut tree: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, p) in procs {
        tree.entry(p.ppid).or_default().push(*pid);
    }
    let agents: HashMap<u32, &str> = procs
        .iter()
        .filter_map(|(pid, p)| agent_cli(&p.argv).map(|c| (*pid, c)))
        .collect();
    let mut tasks = vec![];
    for (&pid, &cli) in &agents {
        // a CLI started by another agent CLI belongs to that one
        let mut parent = procs[&pid].ppid;
        let mut nested = false;
        for _ in 0..64 {
            if agents.contains_key(&parent) {
                nested = true;
                break;
            }
            match procs.get(&parent) {
                Some(p) => parent = p.ppid,
                None => break,
            }
        }
        if nested {
            continue;
        }
        let mut members = vec![];
        let mut stack = vec![pid];
        while let Some(m) = stack.pop() {
            if procs.contains_key(&m) && !members.contains(&m) {
                members.push(m);
                stack.extend(tree.get(&m).into_iter().flatten());
            }
        }
        let cwd = std::fs::read_link(proc_root.join(format!("{pid}/cwd")))
            .ok()
            .map(|c| std::fs::canonicalize(&c).unwrap_or(c));
        let place = cwd.as_deref().and_then(|c| task_of(c, &root));
        let mut meta = serde_json::Map::new();
        if let Some((ws, task)) = place.as_ref().filter(|(_, t)| !t.is_empty()) {
            let dir: PathBuf = root.join(ws).join(task);
            if let Value::Object(m) = read_json(&dir.join(".managed_env.json")) {
                meta.extend(m);
            }
            if let Value::Object(m) = read_json(&dir.join(".task_owner")) {
                meta.extend(
                    m.into_iter()
                        .filter(|(_, v)| !v.is_null() && v.as_str() != Some("")),
                );
            }
        }
        let field = |k: &str| match &meta.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(v @ Value::Number(_)) => v.to_string(),
            _ => String::new(),
        };
        let info = &procs[&pid];
        let argv = &info.argv;
        let model = model_arg(argv);
        let mut children: Vec<String> = members
            .iter()
            .filter(|m| **m != pid)
            .map(|m| procs[m].comm.clone())
            .collect();
        children.sort();
        children.dedup();
        children.truncate(12);
        let (workspace_dir, task_dir) = place.unwrap_or_default();
        tasks.push(Task {
            pid,
            cli: cli.to_string(),
            model,
            workspace_dir,
            task_dir,
            issue_id: field("issue_id"),
            agent_id: field("agent_id"),
            task_id: field("task_id"),
            workspace_id: field("workspace_id"),
            started_at: info.started_at,
            running_seconds: (now - info.started_at).max(0.0),
            cpu: (members.iter().map(|m| procs[m].cpu).sum::<f64>() * 10.0).round() / 10.0,
            rss: members.iter().map(|m| procs[m].rss).sum(),
            process_count: members.len(),
            children,
            context: None,
        });
    }
    tasks.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));
    tasks
}

/// Running tasks with their context window usage (recorded in the history).
pub fn observed_tasks(
    st: &AgentState,
    procs: &HashMap<u32, Proc>,
    proc_root: &Path,
    now: f64,
) -> Vec<Task> {
    let mut tasks = agent_tasks(procs, proc_root, &st.workspaces.root, now);
    st.context.observe(&mut tasks, procs, proc_root, now);
    tasks
}

/// Records the context of running tasks every `every` seconds, so a task's history has no gaps
/// while nobody looks (needs the stats sampler's process view).
pub fn spawn_context_loop(st: Arc<AgentState>, every: Duration) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(sampler) = st.stats.clone() else {
                return;
            };
            let Some(procs) = sampler.processes() else {
                continue;
            };
            let state = st.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || {
                observed_tasks(&state, &procs, sampler.proc_root(), plan_limits::now_secs())
            })
            .await
            {
                tracing::warn!(error = %e, "context sampler worker failed");
            }
        }
    });
}

pub async fn tasks(State(st): State<Arc<AgentState>>) -> Json<Tasks> {
    // the background sampler's newest view; without it (or right after the start) sample now
    let (procs, proc_root) = match st.stats.as_ref().and_then(|s| s.processes()) {
        Some(p) => (
            p,
            st.stats
                .as_ref()
                .map(|s| s.proc_root().to_path_buf())
                .unwrap_or_default(),
        ),
        None => {
            let s = Arc::new(Sampler::new(Duration::from_secs(1), 2));
            let first = s.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || first.sample()).await {
                tracing::warn!(error = %e, "tasks sampler worker failed");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            let second = s.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || second.sample()).await {
                tracing::warn!(error = %e, "tasks sampler worker failed");
            }
            (s.processes().unwrap_or_default(), PathBuf::from("/proc"))
        }
    };
    let now = plan_limits::now_secs();
    let state = st.clone();
    let tasks =
        match tokio::task::spawn_blocking(move || observed_tasks(&state, &procs, &proc_root, now))
            .await
        {
            Ok(tasks) => tasks,
            Err(e) => {
                tracing::warn!(error = %e, "listing running tasks failed");
                vec![]
            }
        };
    Json(Tasks {
        generated_at: now,
        tasks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn recognises_agent_clis() {
        assert_eq!(agent_cli(&argv("/usr/local/bin/claude -p")), Some("claude"));
        assert_eq!(
            agent_cli(&argv(
                "node /usr/lib/node_modules/@openai/codex/bin/codex.js"
            )),
            Some("codex")
        );
        assert_eq!(
            agent_cli(&argv("node /x/@anthropic-ai/claude-code/cli.js")),
            Some("claude")
        );
        assert_eq!(agent_cli(&argv("bun /opt/omp.mjs")), Some("omp"));
        assert_eq!(agent_cli(&argv("bwrap --bind / / claude")), None);
        assert_eq!(agent_cli(&argv("cargo test")), None);
        assert_eq!(agent_cli(&[]), None);
    }

    #[test]
    fn groups_process_trees_into_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspaces");
        let task = root.join("acme-0123456789ab/home-7-abc");
        std::fs::create_dir_all(task.join("workdir")).unwrap();
        std::fs::write(
            task.join(".managed_env.json"),
            r#"{"issue_id": "iss-1", "agent_id": "ag-1", "workspace_id": "ws-1"}"#,
        )
        .unwrap();
        std::fs::write(
            task.join(".task_owner"),
            r#"{"task_id": "t-1", "issue_id": ""}"#,
        )
        .unwrap();
        let proc_root = dir.path().join("proc");
        std::fs::create_dir_all(proc_root.join("10")).unwrap();
        std::os::unix::fs::symlink(task.join("workdir"), proc_root.join("10/cwd")).unwrap();
        let p = |ppid: u32, comm: &str, args: &str, cpu: f64| Proc {
            ppid,
            comm: comm.into(),
            cpu,
            rss: 100,
            started_at: 1000.0,
            argv: argv(args),
        };
        let procs = HashMap::from([
            (1, p(0, "multica", "multica daemon start", 1.0)),
            (10, p(1, "claude", "claude -p --model opus", 20.0)),
            (11, p(10, "cargo", "cargo test", 50.25)),
            (12, p(11, "claude", "claude -p", 5.0)),
        ]);
        let t = agent_tasks(&procs, &proc_root, &root, 1060.0);
        assert_eq!(t.len(), 1, "the nested CLI belongs to its parent: {t:?}");
        let t = &t[0];
        assert_eq!((t.cli.as_str(), t.model.as_str()), ("claude", "opus"));
        assert_eq!(
            (t.workspace_dir.as_str(), t.task_dir.as_str()),
            ("acme-0123456789ab", "home-7-abc")
        );
        assert_eq!(
            (t.issue_id.as_str(), t.agent_id.as_str(), t.task_id.as_str()),
            ("iss-1", "ag-1", "t-1")
        );
        assert_eq!((t.process_count, t.rss), (3, 300));
        assert_eq!(t.cpu, 75.3);
        assert_eq!(t.running_seconds, 60.0);
        assert_eq!(t.children, ["cargo", "claude"]);
    }
}
