//! Discovery, in-use detection and deletion of Multica workspace data directories (HOME-51; was
//! the web UI's `workspace_store.py` behind `workspaces_cli.py`, same rules).
//!
//! The daemon keeps the data of every workspace under one root (`MULTICA_WORKSPACES_ROOT`,
//! default `/data/workspaces`):
//!
//! ```text
//! /data/workspaces/<slug>-<last 12 hex of the workspace id>/   one directory per workspace
//!   home-<issue>-<token>/     one directory per task (run): .task_lock, .task_owner, workdir/ …
//! /data/workspaces/.repos/    git repo cache, shared by all workspaces (never listed)
//! ```
//!
//! Deleting a task directory, or a whole workspace directory, is safe while no task in it runs:
//! the daemon creates new directories for the next task. Everything here is aimed at one rule:
//! **never delete anything that is (or looks) in use.** Signals per task directory (a workspace is
//! in use when one of its tasks is, or a process / recent change outside them says so):
//!
//! 1. a live process has its working directory or an open file inside it;
//! 2. its `.task_lock` is locked right now (`/proc/locks`);
//! 3. it was modified within `WEBUI_ACTIVITY_GRACE` seconds (300);
//! 4. "blind" mode: when the daemon's process is not visible from here (no shared PID namespace),
//!    1 and 2 see nothing; then, unless the daemon reports that no task runs, everything modified
//!    within `WEBUI_BLIND_GRACE` seconds (6 h) counts as in use.
//!
//! Deletion re-scans the one directory right before it, moves it into `<root>/.webui-trash`
//! (atomic rename: the daemon never sees a half-deleted directory) and removes it from there;
//! symlinks are removed, never followed. The web UI's `WEBUI_*` variables still apply
//! (`WEBUI_PROTECT_WORKSPACES`, `WEBUI_TRASH`, `WEBUI_KEEP_TRASH_HOURS`, `WEBUI_SCAN_BUDGET`,
//! `WEBUI_RESOLVE_NAMES`, `WEBUI_ASSUME_SHARED_PID`, `WEBUI_WORKSPACES_ROOT`).

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const INFRA_DIRS: &[&str] = &[".repos", ".webui-trash"];
const TRASH: &str = ".webui-trash";

#[derive(Clone, Debug)]
pub struct Config {
    pub root: PathBuf,
    pub activity_grace: u64,
    pub blind_grace: u64,
    pub scan_budget: Duration,
    pub trash: bool,
    pub keep_trash_hours: f64,
    pub protect: Vec<String>,
    pub resolve_names: bool,
    pub assume_shared_pid: bool,
    /// `/proc` (tests use another).
    pub proc_root: PathBuf,
    /// Program behind the workspace names (`multica workspace list --output json`).
    pub multica: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            root: "/data/workspaces".into(),
            activity_grace: 300,
            blind_grace: 6 * 3600,
            scan_budget: Duration::from_secs(120),
            trash: true,
            keep_trash_hours: 0.0,
            protect: vec![],
            resolve_names: true,
            assume_shared_pid: false,
            proc_root: "/proc".into(),
            multica: "multica".into(),
        }
    }
}

impl Config {
    /// From the environment (the web UI's variable names; `CHANGEME` counts as unset).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| get(k).filter(|v| !v.trim().is_empty() && v != "CHANGEME");
        let num = |k: &str, d: f64| get(k).and_then(|v| v.trim().parse().ok()).unwrap_or(d);
        let flag = |k: &str, d: bool| {
            get(k)
                .map(|v| {
                    !matches!(
                        v.trim().to_lowercase().as_str(),
                        "0" | "false" | "no" | "off"
                    )
                })
                .unwrap_or(d)
        };
        let d = Config::default();
        let root = get("WEBUI_WORKSPACES_ROOT")
            .or_else(|| get("MULTICA_WORKSPACES_ROOT"))
            .map(PathBuf::from)
            .unwrap_or(d.root);
        Config {
            root: std::path::absolute(&root).unwrap_or(root),
            activity_grace: num("WEBUI_ACTIVITY_GRACE", 300.0) as u64,
            blind_grace: num("WEBUI_BLIND_GRACE", 6.0 * 3600.0) as u64,
            scan_budget: Duration::from_secs(num("WEBUI_SCAN_BUDGET", 120.0).max(5.0) as u64),
            trash: flag("WEBUI_TRASH", true),
            keep_trash_hours: num("WEBUI_KEEP_TRASH_HOURS", 0.0),
            protect: get("WEBUI_PROTECT_WORKSPACES")
                .map(|v| {
                    v.split(',')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            resolve_names: flag("WEBUI_RESOLVE_NAMES", true),
            assume_shared_pid: flag("WEBUI_ASSUME_SHARED_PID", false),
            ..d
        }
    }
}

/// What the scan needs from outside the file system, asked before it (async).
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// Workspace id → (name, slug) from the Multica server.
    pub names: NameMap,
    /// The daemon's `/health` (`{"reachable": false}` when it does not answer).
    pub daemon: Value,
}

/// Workspace id → (name, slug).
pub type NameMap = HashMap<String, (String, String)>;

/// Workspace names, asked at most every 5 minutes.
#[derive(Default)]
pub struct Names(tokio::sync::Mutex<Option<(Instant, NameMap)>>);

impl Names {
    pub async fn get(&self, cfg: &Config) -> NameMap {
        let mut c = self.0.lock().await;
        if let Some((at, v)) = c.as_ref()
            && at.elapsed() < Duration::from_secs(300)
        {
            return v.clone();
        }
        let mut names = HashMap::new();
        if cfg.resolve_names {
            let run = tokio::process::Command::new(&cfg.multica)
                .args(["workspace", "list", "--output", "json"])
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            match tokio::time::timeout(Duration::from_secs(15), run).await {
                Ok(Ok(o)) if o.status.success() => {
                    match serde_json::from_slice::<Value>(&o.stdout) {
                        Ok(Value::Array(items)) => {
                            for i in items {
                                if let Some(id) = i["id"].as_str().filter(|id| !id.is_empty()) {
                                    let s = |k: &str| i[k].as_str().unwrap_or_default().to_string();
                                    names.insert(id.to_string(), (s("name"), s("slug")));
                                }
                            }
                        }
                        Ok(other) => tracing::warn!(
                            command = %cfg.multica,
                            output = %other,
                            "workspace name lookup returned unexpected JSON"
                        ),
                        Err(e) => tracing::warn!(
                            command = %cfg.multica,
                            error = %e,
                            "parsing workspace name lookup JSON failed"
                        ),
                    }
                }
                Ok(Ok(o)) => tracing::warn!(
                    command = %cfg.multica,
                    status = %o.status,
                    stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                    "workspace name lookup failed"
                ),
                Ok(Err(e)) => tracing::warn!(
                    command = %cfg.multica,
                    error = %e,
                    "running workspace name lookup failed"
                ),
                Err(_) => tracing::warn!(
                    command = %cfg.multica,
                    timeout_secs = 15,
                    "workspace name lookup timed out"
                ),
            }
        }
        *c = Some((Instant::now(), names.clone()));
        names
    }
}

/// The daemon's local `/health`, reduced to what the scan and the page use.
pub async fn daemon_status(http: &reqwest::Client, url: &str) -> Value {
    let r = http
        .get(format!("{url}/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    match r {
        Ok(r) => match r.json::<Value>().await {
            Ok(v) if v.is_object() => json!({
                "reachable": true,
                "status": v["status"],
                "running_task_count": v["running_task_count"],
                "active_task_count": v["active_task_count"],
            }),
            Ok(_) => {
                tracing::warn!(url, "daemon health returned unexpected JSON");
                json!({"reachable": false, "error": "unexpected answer"})
            }
            Err(e) => {
                tracing::warn!(url, error = %e, "daemon health returned unreadable JSON");
                json!({"reachable": false, "error": "unexpected answer"})
            }
        },
        Err(e) => {
            let error: String = e.to_string().chars().take(200).collect();
            tracing::warn!(url, error = %error, "daemon health check failed");
            json!({"reachable": false, "error": error})
        }
    }
}

// ------------------------------------------------------------------ helpers

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    for (i, unit) in UNITS.iter().enumerate() {
        if v.abs() < 1024.0 || i == UNITS.len() - 1 {
            return if i == 0 {
                format!("{v:.0} {unit}")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1024.0;
    }
    unreachable!()
}

fn mtime(m: &std::fs::Metadata) -> f64 {
    m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9
}

fn now_secs() -> f64 {
    plan_limits::now_secs()
}

/// Size and newest mtime below `path`; symlinks are never followed.
fn walk_size(path: &Path, deadline: Instant) -> (u64, f64, bool) {
    let (mut size, mut newest, mut partial) = (0u64, 0f64, false);
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        if Instant::now() > deadline {
            partial = true;
            break;
        }
        let Ok(entries) = std::fs::read_dir(&current) else {
            partial |= current != path;
            continue;
        };
        for e in entries.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            newest = newest.max(mtime(&m));
            if m.is_dir() {
                stack.push(e.path());
            } else if m.is_file() {
                size += m.len();
            }
        }
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        newest = newest.max(mtime(&m));
    }
    (size, newest, partial)
}

fn read_json(path: &Path) -> serde_json::Map<String, Value> {
    std::fs::read(path)
        .ok()
        .filter(|r| r.len() <= 1 << 20)
        .and_then(|r| serde_json::from_slice::<Value>(&r).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

fn text(m: &serde_json::Map<String, Value>, k: &str) -> String {
    match m.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

fn list_dir(path: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(path)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn under(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

fn pid_entries(proc_root: &Path) -> Vec<u32> {
    std::fs::read_dir(proc_root)
        .map(|d| {
            d.flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// fleet-agent itself and its ancestors.
fn skip_pids(proc_root: &Path) -> HashSet<u32> {
    let mut pids = HashSet::from([0]);
    let mut pid = std::process::id();
    for _ in 0..32 {
        pids.insert(pid);
        let stat =
            std::fs::read_to_string(proc_root.join(format!("{pid}/stat"))).unwrap_or_default();
        match crate::stats::parse_pid_stat(&stat) {
            Some(s) if s.ppid > 1 => pid = s.ppid,
            Some(s) => {
                pids.insert(s.ppid);
                break;
            }
            None => break,
        }
    }
    pids
}

#[derive(Clone, Debug)]
struct ProcHit {
    pid: u32,
    name: String,
    path: PathBuf,
}

/// Processes whose working directory or open files lie inside one of `roots`.
fn scan_processes(proc_root: &Path, roots: &[PathBuf]) -> Vec<ProcHit> {
    let roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| std::fs::canonicalize(r).unwrap_or(r.clone()))
        .collect();
    if roots.is_empty() {
        return vec![];
    }
    let skip = skip_pids(proc_root);
    let mut found = vec![];
    for pid in pid_entries(proc_root) {
        if skip.contains(&pid) {
            continue;
        }
        let dir = proc_root.join(pid.to_string());
        let mut paths: Vec<PathBuf> = std::fs::read_link(dir.join("cwd")).into_iter().collect();
        if let Ok(fds) = std::fs::read_dir(dir.join("fd")) {
            for fd in fds.flatten().take(4096) {
                if let Ok(t) = std::fs::read_link(fd.path())
                    && t.is_absolute()
                {
                    paths.push(t);
                }
            }
        }
        if let Some(hit) = paths
            .into_iter()
            .find(|p| roots.iter().any(|r| under(p, r)))
        {
            let name = std::fs::read_to_string(dir.join("comm"))
                .unwrap_or_default()
                .trim()
                .to_string();
            found.push(ProcHit {
                pid,
                name,
                path: hit,
            });
        }
    }
    found
}

/// Locks held right now (`/proc/locks`): {(device as `major:minor` hex, inode)} and {inode}.
fn locked_inodes(proc_root: &Path) -> (HashSet<(String, u64)>, HashSet<u64>) {
    let (mut locked, mut inodes) = (HashSet::new(), HashSet::new());
    let text = std::fs::read_to_string(proc_root.join("locks")).unwrap_or_default();
    for line in text.lines() {
        for token in line.split_whitespace() {
            let parts: Vec<&str> = token.split(':').collect();
            if let [maj, min, ino] = parts[..]
                && let (Ok(maj), Ok(min), Ok(ino)) = (
                    u64::from_str_radix(maj, 16),
                    u64::from_str_radix(min, 16),
                    ino.parse::<u64>(),
                )
            {
                locked.insert((format!("{maj:02x}:{min:02x}"), ino));
                inodes.insert(ino);
                break;
            }
        }
    }
    (locked, inodes)
}

fn dev_id(m: &std::fs::Metadata) -> String {
    let dev = m.dev();
    // glibc's major()/minor()
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    format!("{major:02x}:{minor:02x}")
}

/// Whether the daemon's process is visible in this PID namespace.
fn daemon_visible(proc_root: &Path) -> bool {
    let own = std::process::id();
    pid_entries(proc_root)
        .into_iter()
        .filter(|p| *p != own)
        .any(|pid| {
            let raw = std::fs::read(proc_root.join(format!("{pid}/cmdline"))).unwrap_or_default();
            let argv: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
            argv.first()
                .is_some_and(|a| a.rsplit(|b| *b == b'/').next() == Some(b"multica"))
                && argv.iter().skip(1).take(2).any(|a| *a == b"daemon")
        })
}

#[derive(Clone, Debug)]
struct View {
    mode: &'static str,
    strict: bool,
}

fn process_view(cfg: &Config, daemon: &Value) -> View {
    let visible = daemon_visible(&cfg.proc_root);
    let running = if daemon["reachable"] == true {
        daemon["running_task_count"].as_i64()
    } else {
        None
    };
    let mode = if visible || cfg.assume_shared_pid {
        "full"
    } else {
        "blind"
    };
    View {
        mode,
        // blind and nothing tells us that no task runs: fall back to the long grace period
        strict: mode == "blind" && running != Some(0),
    }
}

// ------------------------------------------------------------------ scanning

#[derive(Clone, Debug, Default)]
struct TaskDir {
    name: String,
    path: PathBuf,
    size: u64,
    newest: f64,
    created: f64,
    locked: bool,
    task_id: String,
    issue_id: String,
    agent_id: String,
    in_use: bool,
    reasons: Vec<String>,
    protected: bool,
}

impl TaskDir {
    fn deletable(&self) -> bool {
        !self.in_use && !self.protected
    }

    fn json(&self, now: f64) -> Value {
        json!({
            "name": self.name,
            "size_bytes": self.size,
            "size": human_bytes(self.size),
            "newest_mtime": self.newest,
            "created": self.created,
            "last_activity_seconds": (self.newest > 0.0).then(|| (now - self.newest).max(0.0)),
            "locked": self.locked,
            "task_id": self.task_id,
            "issue_id": self.issue_id,
            "agent_id": self.agent_id,
            "in_use": self.in_use,
            "protected": self.protected,
            "deletable": self.deletable(),
            "reasons": self.reasons,
            "has_workdir": self.path.join("workdir").is_dir(),
        })
    }
}

#[derive(Clone, Debug, Default)]
struct Workspace {
    dir: String,
    path: PathBuf,
    workspace_id: String,
    slug: String,
    name: String,
    size: u64,
    newest: f64,
    /// Files of the workspace directory outside the task directories.
    own_newest: f64,
    partial: bool,
    tasks: Vec<TaskDir>,
    in_use: bool,
    reasons: Vec<String>,
    protected: bool,
}

impl Workspace {
    fn deletable(&self) -> bool {
        !self.in_use && !self.protected
    }

    fn json(&self, now: f64) -> Value {
        let deletable: Vec<&TaskDir> = self.tasks.iter().filter(|t| t.deletable()).collect();
        let name = [&self.name, &self.slug, &self.dir]
            .into_iter()
            .find(|s| !s.is_empty());
        json!({
            "dir": self.dir,
            "workspace_id": self.workspace_id,
            "id_short": self.workspace_id.chars().take(8).collect::<String>(),
            "slug": self.slug,
            "name": name,
            "size_bytes": self.size,
            "size": human_bytes(self.size),
            "task_count": self.tasks.len(),
            "tasks": self.tasks.iter().map(|t| t.json(now)).collect::<Vec<_>>(),
            "tasks_in_use": self.tasks.iter().filter(|t| t.in_use).count(),
            "tasks_deletable": deletable.len(),
            "tasks_deletable_size_bytes": deletable.iter().map(|t| t.size).sum::<u64>(),
            "newest_mtime": self.newest,
            "last_activity_seconds": (self.newest > 0.0).then(|| (now - self.newest).max(0.0)),
            "partial": self.partial,
            "in_use": self.in_use,
            "protected": self.protected,
            "deletable": self.deletable(),
            "reasons": self.reasons,
        })
    }
}

fn scan_task(name: &str, path: &Path, deadline: Instant) -> (TaskDir, bool) {
    let (size, newest, partial) = walk_size(path, deadline);
    let created = std::fs::metadata(path)
        .map(|m| mtime(&m).min(m.ctime() as f64 + m.ctime_nsec() as f64 / 1e9))
        .unwrap_or(0.0);
    let owner = read_json(&path.join(".task_owner"));
    let env = read_json(&path.join(".managed_env.json"));
    (
        TaskDir {
            name: name.into(),
            path: path.into(),
            size,
            newest,
            created,
            task_id: text(&owner, "task_id"),
            issue_id: text(&env, "issue_id"),
            agent_id: text(&env, "agent_id"),
            ..Default::default()
        },
        partial,
    )
}

/// Size, tasks and identity of one workspace directory (no in-use detection).
fn scan_workspace(
    entry: &str,
    cfg: &Config,
    ctx: &Context,
    deadline: Instant,
    only_task: Option<&str>,
) -> Option<Workspace> {
    let path = cfg.root.join(entry);
    if !std::fs::symlink_metadata(&path).ok()?.is_dir() {
        return None;
    }
    let mut ws = Workspace {
        dir: entry.into(),
        path: path.clone(),
        ..Default::default()
    };
    let children = list_dir(&path);
    let suffix = entry.rsplit_once('-').map(|(_, s)| s.to_lowercase());
    ws.workspace_id = ctx
        .names
        .keys()
        .find(|id| {
            let hex: String = id.replace('-', "").to_lowercase();
            suffix.as_deref() == Some(&hex[hex.len().saturating_sub(12)..])
        })
        .cloned()
        .unwrap_or_default();
    if ws.workspace_id.is_empty() {
        for c in &children {
            if c.starts_with('.') {
                continue;
            }
            let owner = read_json(&path.join(c).join(".task_owner"));
            let id = text(&owner, "workspace_id");
            if !id.is_empty() {
                ws.workspace_id = id;
                break;
            }
        }
    }
    if let Some((name, slug)) = ctx.names.get(&ws.workspace_id) {
        ws.name = name.clone();
        ws.slug = slug.clone();
    }
    if ws.slug.is_empty() {
        ws.slug = entry
            .rsplit_once('-')
            .map(|(s, _)| s)
            .unwrap_or(entry)
            .into();
    }
    ws.own_newest = std::fs::symlink_metadata(&path)
        .map(|m| mtime(&m))
        .unwrap_or(0.0);
    let mut created = vec![];
    for c in &children {
        if only_task.is_some_and(|t| t != c) {
            continue;
        }
        let child = path.join(c);
        let Ok(m) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if c.starts_with('.') || INFRA_DIRS.contains(&c.as_str()) || !m.is_dir() {
            let (size, newest, partial) = walk_size(&child, deadline);
            ws.size += size;
            ws.own_newest = ws.own_newest.max(newest);
            ws.partial |= partial;
            continue;
        }
        let (task, partial) = scan_task(c, &child, deadline);
        ws.partial |= partial;
        ws.size += task.size;
        ws.newest = ws.newest.max(task.newest);
        if task.created > 0.0 {
            created.push(task.created);
        }
        ws.tasks.push(task);
    }
    ws.newest = ws.newest.max(ws.own_newest);
    ws.tasks.sort_by(|a, b| b.newest.total_cmp(&a.newest));
    let short: String = ws.workspace_id.replace('-', "");
    let short = &short[short.len().saturating_sub(12)..];
    let ids = [
        entry.to_string(),
        ws.workspace_id.clone(),
        ws.slug.clone(),
        format!("{}-{short}", ws.slug),
    ];
    ws.protected = ids
        .iter()
        .any(|id| !id.is_empty() && cfg.protect.contains(id));
    Some(ws)
}

type Locks = (HashSet<(String, u64)>, HashSet<u64>);

fn detect_in_use(ws: &mut Workspace, procs: &[ProcHit], locks: &Locks, cfg: &Config, view: &View) {
    let now = now_secs();
    let grace = cfg.activity_grace;
    let blind_grace = if view.strict { cfg.blind_grace } else { 0 };
    let activity = |newest: f64| -> Vec<String> {
        if newest <= 0.0 {
            return vec![];
        }
        let age = now - newest;
        if grace > 0 && age < grace as f64 {
            return vec![format!(
                "modified {}s ago (grace {grace}s)",
                age.max(0.0) as i64
            )];
        }
        if blind_grace > 0 && age < blind_grace as f64 {
            return vec![format!(
                "modified {} min ago and running tasks are not visible from here (blind grace {} h)",
                (age / 60.0) as i64,
                blind_grace as f64 / 3600.0
            )];
        }
        vec![]
    };
    let proc_reason = |hits: &[&ProcHit]| -> Vec<String> {
        if hits.is_empty() {
            return vec![];
        }
        let mut names: Vec<String> = hits
            .iter()
            .map(|p| {
                if p.name.is_empty() {
                    p.pid.to_string()
                } else {
                    p.name.clone()
                }
            })
            .collect();
        names.sort();
        names.dedup();
        names.truncate(4);
        vec![format!("running process ({})", names.join(", "))]
    };
    let ws_procs: Vec<&ProcHit> = procs.iter().filter(|p| under(&p.path, &ws.path)).collect();
    for task in &mut ws.tasks {
        let hits: Vec<&ProcHit> = ws_procs
            .iter()
            .copied()
            .filter(|p| under(&p.path, &task.path))
            .collect();
        let mut reasons = proc_reason(&hits);
        if let Ok(m) = std::fs::metadata(task.path.join(".task_lock")) {
            // the device of an inode can differ between stat() and /proc/locks (btrfs subvolumes,
            // overlay): an inode-only hit counts too — a false "in use" is the safe direction
            if locks.0.contains(&(dev_id(&m), m.ino())) || locks.1.contains(&m.ino()) {
                task.locked = true;
                reasons.push("task lock held".into());
            }
        }
        reasons.extend(activity(task.newest));
        task.in_use = !reasons.is_empty();
        task.reasons = reasons;
        task.protected = ws.protected;
    }
    let loose: Vec<&ProcHit> = ws_procs
        .iter()
        .copied()
        .filter(|p| !ws.tasks.iter().any(|t| under(&p.path, &t.path)))
        .collect();
    let mut reasons = proc_reason(&loose);
    let busy: Vec<&TaskDir> = ws.tasks.iter().filter(|t| t.in_use).collect();
    for t in busy.iter().take(3) {
        reasons.push(format!("{}: {}", t.name, t.reasons[0]));
    }
    if busy.len() > 3 {
        reasons.push(format!("{} more tasks in use", busy.len() - 3));
    }
    reasons.extend(activity(ws.own_newest));
    ws.in_use = !reasons.is_empty();
    ws.reasons = reasons;
}

fn scan_all(cfg: &Config, ctx: &Context) -> (Vec<Workspace>, View) {
    let deadline = Instant::now() + cfg.scan_budget;
    let mut list: Vec<Workspace> = list_dir(&cfg.root)
        .iter()
        .filter(|e| !e.starts_with('.') && !INFRA_DIRS.contains(&e.as_str()))
        .filter_map(|e| scan_workspace(e, cfg, ctx, deadline, None))
        .collect();
    let view = process_view(cfg, &ctx.daemon);
    let roots: Vec<PathBuf> = list.iter().map(|w| w.path.clone()).collect();
    let procs = scan_processes(&cfg.proc_root, &roots);
    let locks = locked_inodes(&cfg.proc_root);
    for ws in &mut list {
        detect_in_use(ws, &procs, &locks, cfg, &view);
    }
    (list, view)
}

/// All workspaces with size, activity and in-use state (no absolute paths).
pub fn snapshot(cfg: &Config, ctx: &Context) -> Value {
    let started = Instant::now();
    let (mut list, view) = scan_all(cfg, ctx);
    list.sort_by_key(|w| std::cmp::Reverse(w.size));
    let now = now_secs();
    let tasks: Vec<&TaskDir> = list.iter().flat_map(|w| &w.tasks).collect();
    let deletable: Vec<&Workspace> = list.iter().filter(|w| w.deletable()).collect();
    let idle: Vec<&&TaskDir> = tasks.iter().filter(|t| t.deletable()).collect();
    let total: u64 = list.iter().map(|w| w.size).sum();
    let del_size: u64 = deletable.iter().map(|w| w.size).sum();
    let idle_size: u64 = idle.iter().map(|t| t.size).sum();
    json!({
        "generated_at": now,
        "scan_seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        "grace_seconds": cfg.activity_grace,
        "protect": cfg.protect,
        "daemon": ctx.daemon,
        "process_mode": view.mode,
        "workspaces": list.iter().map(|w| w.json(now)).collect::<Vec<_>>(),
        "totals": {
            "workspace_count": list.len(),
            "task_count": tasks.len(),
            "size_bytes": total,
            "size": human_bytes(total),
            "in_use_count": list.iter().filter(|w| w.in_use).count(),
            "tasks_in_use": tasks.iter().filter(|t| t.in_use).count(),
            "deletable_count": deletable.len(),
            "deletable_size_bytes": del_size,
            "deletable_size": human_bytes(del_size),
            "deletable_task_count": idle.len(),
            "deletable_task_size_bytes": idle_size,
            "deletable_task_size": human_bytes(idle_size),
        },
    })
}

// ------------------------------------------------------------------ deletion

#[derive(Debug)]
pub struct DeleteError {
    pub message: String,
    pub status: u16,
    pub reasons: Vec<String>,
}

fn refuse(message: impl Into<String>, status: u16) -> DeleteError {
    DeleteError {
        message: message.into(),
        status,
        reasons: vec![],
    }
}

fn validate_name(name: &str, what: &str) -> Result<(), DeleteError> {
    if name.is_empty() {
        return Err(refuse(format!("{what} is required"), 400));
    }
    if name == "." || name == ".." || name.starts_with('.') || name.contains(['/', '\\', '\0']) {
        return Err(refuse(format!("invalid {what}"), 400));
    }
    Ok(())
}

fn validate_dir(parent: &Path, name: &str, what: &str) -> Result<PathBuf, DeleteError> {
    validate_name(name, what)?;
    let path = parent.join(name);
    let real_parent = std::fs::canonicalize(parent).unwrap_or(parent.to_path_buf());
    let real_dir = path
        .parent()
        .map(|p| std::fs::canonicalize(p).unwrap_or(p.to_path_buf()));
    if real_dir.as_deref() != Some(real_parent.as_path()) {
        return Err(refuse(
            format!("{what} is outside the workspaces root"),
            400,
        ));
    }
    match std::fs::symlink_metadata(&path) {
        Err(_) => Err(refuse(format!("{what} does not exist"), 404)),
        Ok(m) if !m.is_dir() => Err(refuse("not a directory", 400)),
        Ok(_) => Ok(path),
    }
}

/// Removes a tree, fixing permissions of own directories first; returns paths that survived
/// (files a nested rootful container created as root cannot be removed by the agent user). Symlinks
/// are removed, never followed or chmod()ed.
fn rmtree_force(path: &Path) -> Vec<PathBuf> {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let fix = |p: &Path| {
        if let Ok(m) = std::fs::symlink_metadata(p)
            && m.is_dir()
            && m.uid() == uid
            && m.mode() & 0o700 != 0o700
        {
            let _ = std::fs::set_permissions(
                p,
                std::fs::Permissions::from_mode((m.mode() & 0o7777) | 0o700),
            );
        }
    };
    fn remove(p: &Path, fix: &dyn Fn(&Path), surviving: &mut Vec<PathBuf>) {
        let Ok(m) = std::fs::symlink_metadata(p) else {
            return;
        };
        if m.is_dir() {
            fix(p);
            if let Ok(entries) = std::fs::read_dir(p) {
                for e in entries.flatten() {
                    remove(&e.path(), fix, surviving);
                }
            }
            match std::fs::remove_dir(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => surviving.push(p.into()),
                _ => {}
            }
        } else {
            match std::fs::remove_file(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => surviving.push(p.into()),
                _ => {}
            }
        }
    }
    let mut surviving = vec![];
    remove(path, &fix, &mut surviving);
    surviving.truncate(20);
    surviving
}

fn purge_trash(root: &Path, keep_hours: f64) {
    let trash = root.join(TRASH);
    let now = now_secs();
    for e in list_dir(&trash) {
        let p = trash.join(e);
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if (now - mtime(&m)) / 3600.0 >= keep_hours {
            rmtree_force(&p);
        }
    }
}

fn remove_dir(
    path: &Path,
    label: &str,
    cfg: &Config,
    result: &mut Value,
) -> Result<(), DeleteError> {
    let mut staging = path.to_path_buf();
    if cfg.trash {
        let trash = cfg.root.join(TRASH);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        staging = trash.join(format!(
            "{label}.{}.{:06x}",
            nanos / 1_000_000_000,
            (nanos as u64 ^ std::process::id() as u64) & 0xff_ffff
        ));
        let moved = std::fs::create_dir_all(&trash)
            .and_then(|_| std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o700)))
            .and_then(|_| std::fs::rename(path, &staging));
        if let Err(e) = moved {
            return Err(refuse(
                format!("could not move the directory into the trash: {e}"),
                500,
            ));
        }
        // the trash is purged by age: start counting now
        let _ = std::fs::File::open(&staging)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        result["trashed"] = json!(true);
    }
    let left: Vec<String> = rmtree_force(&staging)
        .iter()
        .map(|p| p.strip_prefix(&cfg.root).unwrap_or(p).display().to_string())
        .collect();
    result["leftovers"] = json!(left);
    if cfg.trash {
        purge_trash(&cfg.root, cfg.keep_trash_hours);
    }
    Ok(())
}

/// The one workspace (or one task of it), scanned on its own right before deleting.
fn fresh_state(cfg: &Config, ctx: &Context, dir: &str, task: Option<&str>) -> Option<Workspace> {
    let deadline = Instant::now() + cfg.scan_budget;
    let mut ws = scan_workspace(dir, cfg, ctx, deadline, task)?;
    let view = process_view(cfg, &ctx.daemon);
    let procs = scan_processes(&cfg.proc_root, std::slice::from_ref(&ws.path));
    detect_in_use(&mut ws, &procs, &locked_inodes(&cfg.proc_root), cfg, &view);
    Some(ws)
}

fn delete_one(
    cfg: &Config,
    ctx: &Context,
    dir: &str,
    task: Option<&str>,
    confirm: &str,
) -> Result<Value, DeleteError> {
    let ws_path = validate_dir(&cfg.root, dir, "workspace directory")?;
    let path = match task {
        Some(t) => validate_dir(&ws_path, t, "task directory")?,
        None => ws_path,
    };
    let expected = task.unwrap_or(dir);
    if confirm.trim() != expected {
        return Err(refuse(
            format!(
                "confirmation does not match the {} directory",
                if task.is_some() { "task" } else { "workspace" }
            ),
            400,
        ));
    }
    let current = fresh_state(cfg, ctx, dir, task)
        .ok_or_else(|| refuse("workspace directory does not exist", 404))?;
    let (size, protected, in_use, reasons) = match task {
        Some(t) => {
            let e = current
                .tasks
                .iter()
                .find(|x| x.name == t)
                .ok_or_else(|| refuse("task directory does not exist", 404))?;
            (e.size, e.protected, e.in_use, e.reasons.clone())
        }
        None => (
            current.size,
            current.protected,
            current.in_use,
            current.reasons.clone(),
        ),
    };
    if protected {
        return Err(refuse(
            "workspace is protected by WEBUI_PROTECT_WORKSPACES",
            403,
        ));
    }
    if in_use {
        return Err(DeleteError {
            message: format!(
                "{} is in use",
                if task.is_some() { "task" } else { "workspace" }
            ),
            status: 409,
            reasons,
        });
    }
    let mut result = json!({
        "dir": dir, "task": task, "size_bytes": size, "size": human_bytes(size),
        "dry_run": false, "trashed": false, "leftovers": [],
    });
    let label = match task {
        Some(t) => format!("{dir}__{t}"),
        None => dir.to_string(),
    };
    remove_dir(&path, &label, cfg, &mut result)?;
    Ok(result)
}

/// Deletes workspaces (`{"dir", "confirm"}`) or task directories (`{"dir", "task", "confirm"}`):
/// `{"deleted", "failed", "skipped"}` (skipped = protected or in use).
pub fn delete_many(cfg: &Config, ctx: &Context, request: &Value) -> Result<Value, DeleteError> {
    let items = match request.get("items") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return Err(refuse("nothing selected", 400)),
    };
    if items.len() > 200 {
        return Err(refuse("too many items selected at once", 400));
    }
    let (mut deleted, mut failed, mut skipped) = (vec![], vec![], vec![]);
    for item in items {
        let Some(obj) = item.as_object() else {
            failed.push(
                json!({"dir": "", "task": null, "error": "invalid request item", "status": 400}),
            );
            continue;
        };
        let s = |k: &str| match obj.get(k) {
            Some(Value::String(v)) => v.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        };
        let (dir, task, confirm) = (s("dir"), s("task"), s("confirm"));
        let task = Some(task.as_str()).filter(|t| !t.is_empty());
        match delete_one(cfg, ctx, &dir, task, &confirm) {
            Ok(r) => deleted.push(r),
            Err(e) => {
                if e.status >= 500 {
                    tracing::warn!(dir = %dir, task = ?task, status = e.status, error = %e.message, "deleting workspace data failed");
                } else {
                    tracing::debug!(dir = %dir, task = ?task, status = e.status, error = %e.message, "deleting workspace data refused");
                }
                let entry = json!({"dir": dir, "task": task, "error": e.message,
                                   "status": e.status, "reasons": e.reasons});
                if matches!(e.status, 403 | 409) {
                    skipped.push(entry);
                } else {
                    failed.push(entry);
                }
            }
        }
    }
    Ok(json!({"deleted": deleted, "failed": failed, "skipped": skipped, "dry_run": false}))
}

// ------------------------------------------------------------------ automatic cleanup

/// Share of the file system holding `path` that is still free for unprivileged writers.
pub fn free_share(path: &Path) -> Option<f64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs only writes into the zeroed struct we own; `c` is NUL-terminated.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 || s.f_blocks == 0 {
        return None;
    }
    Some(s.f_bavail as f64 / s.f_blocks as f64)
}

/// `<workspace>/<task>` of every task directory (two `readdir`s, cheap): a new entry means a
/// new task started.
pub fn task_dirs(root: &Path) -> HashSet<String> {
    list_dir(root)
        .into_iter()
        .filter(|w| !w.starts_with('.'))
        .flat_map(|w| {
            list_dir(&root.join(&w))
                .into_iter()
                .filter(|t| !t.starts_with('.'))
                .map(move |t| format!("{w}/{t}"))
        })
        .collect()
}

/// Frees space when less than `min_free` (share, 0..1) of the file system is free: empties the
/// trash, then deletes the least recently used deletable data one at a time, re-checking the free
/// space after each, until `min_free` is reached or nothing deletable is left. Candidates are idle
/// whole workspaces and, inside workspaces that are in use, their idle task directories. The same
/// rules as a manual deletion apply ([`delete_one`] scans the directory again right before it);
/// workspaces whose scan did not finish are left alone.
pub fn free_up(
    cfg: &Config,
    ctx: &Context,
    min_free: f64,
    free: &dyn Fn() -> Option<f64>,
) -> Value {
    let before = free();
    let mut result = json!({"free_before": before, "deleted": [], "skipped": []});
    if before.is_none_or(|f| f >= min_free) {
        result["free_after"] = json!(before);
        return result;
    }
    // under pressure the trash is not kept: it counts against the same disk
    let cfg = &Config {
        keep_trash_hours: 0.0,
        ..cfg.clone()
    };
    purge_trash(&cfg.root, 0.0);
    let (list, _) = scan_all(cfg, ctx);
    let mut candidates: Vec<(f64, String, Option<String>)> = vec![];
    for ws in list.iter().filter(|w| !w.partial) {
        if ws.deletable() {
            candidates.push((ws.newest, ws.dir.clone(), None));
        } else {
            candidates.extend(
                ws.tasks
                    .iter()
                    .filter(|t| t.deletable())
                    .map(|t| (t.newest, ws.dir.clone(), Some(t.name.clone()))),
            );
        }
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut deleted, mut skipped) = (vec![], vec![]);
    for (_, dir, task) in candidates {
        if free().is_none_or(|f| f >= min_free) {
            break;
        }
        let confirm = task.clone().unwrap_or_else(|| dir.clone());
        match delete_one(cfg, ctx, &dir, task.as_deref(), &confirm) {
            Ok(r) => deleted.push(r),
            Err(e) => skipped.push(json!({"dir": dir, "task": task, "error": e.message})),
        }
    }
    result["deleted"] = json!(deleted);
    result["skipped"] = json!(skipped);
    result["free_after"] = json!(free());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age(path: &Path, seconds: u64) {
        let t = std::time::SystemTime::now() - Duration::from_secs(seconds);
        std::fs::File::open(path).unwrap().set_modified(t).unwrap();
    }

    /// root/acme-0123456789ab/{home-1 (old), home-2 (fresh)}, all aged except `home-2`.
    fn setup(dir: &Path) -> Config {
        let root = dir.join("workspaces");
        for t in ["home-1", "home-2"] {
            let task = root.join("acme-0123456789ab").join(t);
            std::fs::create_dir_all(task.join("workdir")).unwrap();
            std::fs::write(task.join("workdir/file"), "12345").unwrap();
            std::fs::write(
                task.join(".task_owner"),
                r#"{"task_id": "t", "workspace_id": "w-1"}"#,
            )
            .unwrap();
            std::fs::write(task.join(".managed_env.json"), r#"{"issue_id": "iss"}"#).unwrap();
        }
        std::fs::create_dir_all(root.join(".repos/x")).unwrap();
        std::fs::create_dir_all(root.join("other-ffffffffffff")).unwrap();
        let old = root.join("acme-0123456789ab/home-1");
        for p in [
            old.join("workdir/file"),
            old.join("workdir"),
            old.join(".task_owner"),
            old.join(".managed_env.json"),
            old.clone(),
            root.join("acme-0123456789ab"),
            root.join("other-ffffffffffff"),
        ] {
            age(&p, 3 * 3600);
        }
        let proc_root = dir.join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        // the daemon is visible: full process view, no blind grace
        std::fs::create_dir_all(proc_root.join("50")).unwrap();
        std::fs::write(
            proc_root.join("50/cmdline"),
            b"/usr/bin/multica\0daemon\0start\0",
        )
        .unwrap();
        Config {
            root,
            proc_root,
            resolve_names: false,
            ..Default::default()
        }
    }

    fn ctx() -> Context {
        Context {
            names: HashMap::from([(
                "aaaaaaaa-bbbb-cccc-dddd-0123456789ab".to_string(),
                ("Acme".to_string(), "acme".to_string()),
            )]),
            daemon: json!({"reachable": true, "running_task_count": 1}),
        }
    }

    #[test]
    fn lists_workspaces_with_in_use_state() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = setup(dir.path());
        let v = snapshot(&cfg, &ctx());
        let ws = v["workspaces"].as_array().unwrap();
        assert_eq!(ws.len(), 2, "{v}");
        let acme = &ws[0];
        assert_eq!(acme["name"], "Acme");
        assert_eq!(acme["workspace_id"], "aaaaaaaa-bbbb-cccc-dddd-0123456789ab");
        assert_eq!(acme["task_count"], 2);
        assert!(acme["size_bytes"].as_u64().unwrap() >= 10);
        let tasks = acme["tasks"].as_array().unwrap();
        // newest first: home-2 was just written (grace), home-1 is idle
        assert_eq!(tasks[0]["name"], "home-2");
        assert_eq!(tasks[0]["in_use"], true);
        assert!(tasks[0]["reasons"][0].as_str().unwrap().contains("grace"));
        assert_eq!(tasks[1]["deletable"], true);
        assert_eq!(tasks[1]["issue_id"], "iss");
        assert_eq!(acme["in_use"], true);
        assert_eq!(ws[1]["dir"], "other-ffffffffffff");
        assert_eq!(ws[1]["deletable"], true);
        assert_eq!(v["process_mode"], "full");
        assert!(
            !v.to_string().contains(dir.path().to_str().unwrap()),
            "no paths"
        );
    }

    #[test]
    fn blind_mode_keeps_recent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = setup(dir.path());
        std::fs::remove_dir_all(cfg.proc_root.join("50")).unwrap();
        let v = snapshot(&cfg, &ctx());
        assert_eq!(v["process_mode"], "blind");
        let other = &v["workspaces"][1];
        assert_eq!(other["in_use"], true, "{other}");
        assert!(
            other["reasons"][0]
                .as_str()
                .unwrap()
                .contains("blind grace")
        );
        // the daemon says no task runs: the short grace applies again
        let mut c = ctx();
        c.daemon = json!({"reachable": true, "running_task_count": 0});
        assert_eq!(snapshot(&cfg, &c)["workspaces"][1]["in_use"], false);
        cfg.assume_shared_pid = true;
        assert_eq!(snapshot(&cfg, &ctx())["process_mode"], "full");
    }

    #[test]
    fn deletes_only_what_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = setup(dir.path());
        let ws = cfg.root.join("acme-0123456789ab");
        let req = json!({"items": [
            {"dir": "acme-0123456789ab", "task": "home-1", "confirm": "home-1"},
            {"dir": "acme-0123456789ab", "task": "home-2", "confirm": "home-2"},
            {"dir": "acme-0123456789ab", "confirm": "acme-0123456789ab"},
            {"dir": "other-ffffffffffff", "confirm": "wrong"},
            {"dir": "../etc", "confirm": "../etc"},
            {"dir": ".repos", "confirm": ".repos"},
            {"dir": "missing", "confirm": "missing"},
            "nope"
        ]});
        let v = delete_many(&cfg, &ctx(), &req).unwrap();
        assert_eq!(v["deleted"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["deleted"][0]["task"], "home-1");
        assert_eq!(v["deleted"][0]["trashed"], true);
        assert!(!ws.join("home-1").exists());
        assert!(ws.join("home-2").exists());
        let skipped = v["skipped"].as_array().unwrap();
        assert_eq!(skipped.len(), 2, "{v}"); // home-2 and the workspace are in use
        assert_eq!(skipped[0]["status"], 409);
        let failed: Vec<&str> = v["failed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["error"].as_str().unwrap())
            .collect();
        assert_eq!(
            failed,
            [
                "confirmation does not match the workspace directory",
                "invalid workspace directory",
                "invalid workspace directory",
                "workspace directory does not exist",
                "invalid request item"
            ]
        );
        // the trash is emptied right away (keep 0 h)
        assert!(list_dir(&cfg.root.join(TRASH)).is_empty());
        assert!(delete_many(&cfg, &ctx(), &json!({"items": []})).is_err());
    }

    #[test]
    fn frees_space_oldest_first_until_enough_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = setup(dir.path());
        let other = cfg.root.join("other-ffffffffffff");
        age(&other, 5 * 3600);
        let acme = cfg.root.join("acme-0123456789ab");
        // enough free: nothing happens
        let v = free_up(&cfg, &ctx(), 0.25, &|| Some(0.5));
        assert_eq!(v["deleted"], json!([]), "{v}");
        assert!(other.exists());
        // the oldest idle data goes first, then the check stops it
        let freed = || if other.exists() { Some(0.1) } else { Some(0.3) };
        let v = free_up(&cfg, &ctx(), 0.25, &freed);
        assert_eq!(v["deleted"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["deleted"][0]["dir"], "other-ffffffffffff");
        assert_eq!(v["free_after"], 0.3);
        assert!(!other.exists());
        assert!(acme.join("home-1").exists());
        // still short: the idle task of the workspace in use, never the fresh one
        let v = free_up(&cfg, &ctx(), 0.25, &|| Some(0.1));
        assert_eq!(v["deleted"].as_array().unwrap().len(), 1, "{v}");
        assert_eq!(v["deleted"][0]["task"], "home-1");
        assert!(!acme.join("home-1").exists());
        assert!(acme.join("home-2").exists());
        assert!(list_dir(&cfg.root.join(TRASH)).is_empty());
        assert!(cfg.root.join(".repos/x").exists());
    }

    #[test]
    fn lists_task_dirs_and_free_share() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = setup(dir.path());
        let mut dirs: Vec<String> = task_dirs(&cfg.root).into_iter().collect();
        dirs.sort();
        assert_eq!(
            dirs,
            ["acme-0123456789ab/home-1", "acme-0123456789ab/home-2"]
        );
        let f = free_share(&cfg.root).unwrap();
        assert!((0.0..=1.0).contains(&f));
        assert!(free_share(&cfg.root.join("missing")).is_none());
    }

    #[test]
    fn protected_and_locked_tasks_stay() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = setup(dir.path());
        cfg.protect = vec!["other".into()];
        let v = delete_many(
            &cfg,
            &ctx(),
            &json!({"items": [{"dir": "other-ffffffffffff", "confirm": "other-ffffffffffff"}]}),
        )
        .unwrap();
        assert_eq!(v["skipped"][0]["status"], 403, "{v}");
        // a held task lock
        cfg.protect.clear();
        let lock = cfg.root.join("acme-0123456789ab/home-1/.task_lock");
        std::fs::write(&lock, "").unwrap();
        age(&lock, 3 * 3600);
        // the device in /proc/locks can differ from stat(): the inode alone counts
        let ino = std::fs::metadata(&lock).unwrap().ino();
        std::fs::write(
            cfg.proc_root.join("locks"),
            format!("1: FLOCK  ADVISORY  WRITE 443 00:00:{ino} 0 EOF\n"),
        )
        .unwrap();
        let v = snapshot(&cfg, &ctx());
        let tasks = v["workspaces"][0]["tasks"].as_array().unwrap();
        let task = tasks.iter().find(|t| t["name"] == "home-1").unwrap();
        assert_eq!(task["locked"], true, "{task}");
        let other = tasks.iter().find(|t| t["name"] == "home-2").unwrap();
        assert_eq!(other["locked"], false);
        assert_eq!(task["in_use"], true);
    }

    #[test]
    fn removes_unwritable_own_directories_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("t");
        std::fs::create_dir_all(t.join("ro/inner")).unwrap();
        std::fs::write(t.join("ro/inner/f"), "x").unwrap();
        let target = dir.path().join("keep");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, t.join("link")).unwrap();
        std::fs::set_permissions(t.join("ro"), std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(rmtree_force(&t).is_empty());
        assert!(!t.exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
    }
}
