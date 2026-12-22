//! Context window usage of running agent CLIs (HOME-56), reported in `GET /v1/tasks`.
//!
//! Every CLI writes the token usage of each model call into its own session store; the newest
//! call's prompt + output is what the context holds right now. The store of a running task is
//! found through the process (`/proc/<pid>/environ`, open files, cwd) and read in its mount
//! namespace (`/proc/<pid>/root/…`, falling back to the same path outside: the sandbox keeps
//! per-agent homes at the same path):
//!
//! | CLI | Store | Used | Window |
//! |---|---|---|---|
//! | `claude` | `$CLAUDE_CONFIG_DIR/projects/<slug(cwd)>/*.jsonl` | last `assistant` `message.usage`: input + cache read + cache creation + output | Claude Code's rules ([`claude_code_window`]): 1M for models with a native 1M window (Fable, Mythos, Opus 4.7+, Sonnet 5+, Haiku 5.5+), for `[1m]` and when more is used; else 200k; 200k for all with `CLAUDE_CODE_DISABLE_1M_CONTEXT` |
//! | `codex` | open `rollout-*.jsonl` (or `$CODEX_HOME/sessions`) | last `token_count` event `info.last_token_usage.total_tokens` | `info.model_context_window` |
//! | `pi`, `omp` | `~/.pi/agent/sessions`, `~/.omp/agent/sessions` (or `--session`, `--session-dir`) | last assistant `usage`: `totalTokens` (or the sum of its parts) | `models.json` / `models.yml` `contextWindow` |
//!
//! Unknown windows fall back to a small table by model name ([`window_of_model`]); without one
//! the portal shows only the absolute value. Formats change with CLI updates: every parser is
//! lenient and returns `None` instead of failing. Readings are cached by size and mtime of the
//! source, so the 10 s background loop and the portal's polls only read a file again when it
//! changed. Each running task keeps a short history (halved in resolution when full) that ends
//! with the task; fleet-agent restarts start empty.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use crate::stats::Proc;
use crate::tasks::Task;

/// Points kept per task; when full, every second point is dropped (the whole run stays visible).
const HISTORY: usize = 240;
/// Bytes read from the end of a JSONL session first, then the larger tail.
const TAILS: [u64; 2] = [512 * 1024, 8 * 1024 * 1024];

/// One point of a task's context history.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Point {
    /// Unix seconds.
    pub t: f64,
    pub used: u64,
}

/// Context window usage of one running task.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Context {
    /// Tokens in the context after the newest model call.
    pub used: u64,
    /// Size of the model's context window; `None` = unknown.
    pub window: Option<u64>,
    /// Model the session reports (may differ from `--model`).
    pub model: String,
    /// Unix seconds of the newest reading's source change.
    pub updated_at: f64,
    /// Times the context shrank by more than a third (compaction / new session).
    pub compactions: u32,
    pub history: Vec<Point>,
}

/// What a session store says about its newest model call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub used: u64,
    pub window: Option<u64>,
    pub model: String,
    /// Provider (Pi, OMP), for the catalog lookup.
    pub provider: String,
}

fn u(v: &Value, path: &[&str]) -> u64 {
    let mut cur = v;
    for p in path {
        match cur.get(p) {
            Some(n) => cur = n,
            None => return 0,
        }
    }
    cur.as_u64()
        .or_else(|| cur.as_f64().map(|f| f.max(0.0) as u64))
        .unwrap_or(0)
}

fn s(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// JSON objects of a JSONL file's tail, newest first; `f` returns the first match.
fn scan_tail<T>(path: &Path, mut f: impl FnMut(&Value) -> Option<T>) -> Option<T> {
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    for tail in TAILS {
        let start = size.saturating_sub(tail);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut data = Vec::new();
        file.by_ref().take(tail).read_to_end(&mut data).ok()?;
        let mut lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0); // partial first line
        }
        for line in lines.iter().rev().filter(|l| !l.is_empty()) {
            if let Ok(v @ Value::Object(_)) = serde_json::from_slice::<Value>(line)
                && let Some(r) = f(&v)
            {
                return Some(r);
            }
        }
        if start == 0 {
            break;
        }
    }
    None
}

/// Claude Code transcript: the newest main-thread `assistant` entry with usage.
pub fn read_claude(path: &Path) -> Option<Reading> {
    scan_tail(path, |v| {
        if s(v, "type") != "assistant" || v.get("isSidechain") == Some(&Value::Bool(true)) {
            return None;
        }
        let msg = v.get("message")?;
        let usage = msg.get("usage")?;
        let model = s(msg, "model");
        if model == "<synthetic>" {
            return None;
        }
        let used = u(usage, &["input_tokens"])
            + u(usage, &["cache_read_input_tokens"])
            + u(usage, &["cache_creation_input_tokens"])
            + u(usage, &["output_tokens"]);
        (used > 0).then(|| Reading {
            used,
            model,
            ..Default::default()
        })
    })
}

/// Codex rollout: the newest `token_count` event (it carries the window), plus the model of the
/// newest `turn_context`.
pub fn read_codex(path: &Path) -> Option<Reading> {
    let mut r = scan_tail(path, |v| {
        let p = v.get("payload")?;
        if s(p, "type") != "token_count" {
            return None;
        }
        let info = p.get("info").filter(|i| i.is_object())?;
        let last = info.get("last_token_usage")?;
        let used = match u(last, &["total_tokens"]) {
            0 => u(last, &["input_tokens"]) + u(last, &["output_tokens"]),
            n => n,
        };
        let window = u(info, &["model_context_window"]);
        (used > 0).then(|| Reading {
            used,
            window: (window > 0).then_some(window),
            ..Default::default()
        })
    })?;
    r.model = scan_tail(path, |v| {
        let p = v.get("payload")?;
        (s(v, "type") == "turn_context")
            .then(|| s(p, "model"))
            .filter(|m| !m.is_empty())
    })
    .unwrap_or_default();
    Some(r)
}

/// Pi / Oh My Pi session: the newest assistant message with usage.
pub fn read_pi(path: &Path) -> Option<Reading> {
    scan_tail(path, |v| {
        let msg = v.get("message")?;
        if s(msg, "role") != "assistant" {
            return None;
        }
        let usage = msg.get("usage")?;
        let used = match u(usage, &["totalTokens"]) {
            0 => {
                u(usage, &["input"])
                    + u(usage, &["output"])
                    + u(usage, &["cacheRead"])
                    + u(usage, &["cacheWrite"])
            }
            n => n,
        };
        (used > 0).then(|| Reading {
            used,
            model: s(msg, "model"),
            provider: s(msg, "provider"),
            ..Default::default()
        })
    })
}

/// The `cwd` in a Pi / OMP session header (first line), if any.
fn pi_session_cwd(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = vec![0u8; 8192];
    let n = f.read(&mut head).ok()?;
    let line = head[..n].split(|b| *b == b'\n').next()?;
    let v: Value = serde_json::from_slice(line).ok()?;
    v.get("cwd").and_then(Value::as_str).map(str::to_string)
}

/// Known context windows by model name, for CLIs whose store does not say (lowercase match).
pub fn window_of_model(model: &str) -> Option<u64> {
    let m = model.to_ascii_lowercase();
    let table: &[(&str, u64)] = &[
        ("[1m]", 1_000_000),
        ("gpt-5", 400_000),
        ("gpt-4.1", 1_047_576),
        ("gpt-4o", 128_000),
        ("o3", 200_000),
        ("o4-mini", 200_000),
        ("gemini", 1_048_576),
        ("kimi", 262_144),
        ("qwen3-coder", 262_144),
        ("glm-4.5", 131_072),
        ("glm", 200_000),
        ("minimax", 204_800),
        ("deepseek", 131_072),
        ("grok-code", 256_000),
        ("grok-4", 256_000),
    ];
    if let Some(c) = claude_model(&m) {
        return Some(if c.api_1m() { 1_000_000 } else { 200_000 });
    }
    table.iter().find(|(k, _)| m.contains(k)).map(|(_, w)| *w)
}

/// A Claude model recognized in a model ID: family and version (`None` = an alias such as
/// `opus`, which Claude Code resolves to the current version).
#[derive(Debug, PartialEq)]
struct ClaudeModel {
    family: &'static str,
    version: Option<(u32, u32)>,
}

impl ClaudeModel {
    /// Has a 1M window without `[1m]` in Claude Code (and on the API from these versions on).
    fn native_1m(&self) -> bool {
        let Some(v) = self.version else {
            return true; // the aliases resolve to current models, all with a native 1M window
        };
        match self.family {
            "fable" | "mythos" => true,
            "opus" => v >= (4, 7),
            "sonnet" => v >= (5, 0),
            "haiku" => v >= (5, 5),
            _ => false,
        }
    }

    /// Context window on the Messages API: Opus / Sonnet 4.6 also have 1M there.
    fn api_1m(&self) -> bool {
        self.native_1m()
            || matches!(self.family, "opus" | "sonnet") && self.version.is_some_and(|v| v >= (4, 6))
    }
}

/// The Claude model in a lowercase ID: `claude-opus-5-5`, `claude-sonnet-4-5-20250929`,
/// `us.anthropic.claude-opus-4-8`, `claude-3-5-sonnet-20241022`, `opus[1m]`, `best`.
fn claude_model(m: &str) -> Option<ClaudeModel> {
    let m = m.replace("[1m]", "");
    let words: Vec<&str> = m.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    if let [alias] = words.as_slice() {
        let family = match *alias {
            "opus" | "best" | "default" | "opusplan" => "opus",
            "sonnet" => "sonnet",
            "haiku" => "haiku",
            "fable" => "fable",
            _ => return None,
        };
        return Some(ClaudeModel {
            family,
            version: None,
        });
    }
    let claude = words.iter().position(|w| *w == "claude")?;
    let words = &words[claude + 1..];
    let (at, family) = words.iter().enumerate().find_map(|(i, w)| {
        ["opus", "sonnet", "haiku", "fable", "mythos"]
            .into_iter()
            .find(|f| f == w)
            .map(|f| (i, f))
    })?;
    // version numbers are short (a date such as 20250929 is not one)
    let nums = |ws: &[&str]| -> Vec<u32> {
        ws.iter()
            .take_while(|w| w.len() <= 2 && w.chars().all(|c| c.is_ascii_digit()))
            .filter_map(|w| w.parse().ok())
            .collect()
    };
    let mut v = nums(&words[at + 1..]);
    if v.is_empty() {
        v = nums(&words[..at]); // claude-3-5-sonnet-…
    }
    let version = match v.as_slice() {
        [] => None,
        [major] => Some((*major, 0)),
        [major, minor, ..] => Some((*major, *minor)),
    };
    Some(ClaudeModel { family, version })
}

/// The context window Claude Code gives a session on `model` (`--model` / `ANTHROPIC_MODEL`
/// value or the transcript's model): 1M for a native 1M model or with `[1m]`, 200k otherwise,
/// 200k for every model with `CLAUDE_CODE_DISABLE_1M_CONTEXT`. An ID Claude Code does not
/// recognize takes `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, else the known window of the model, else
/// the 1M Claude Code assumes.
pub fn claude_code_window(
    model: &str,
    one_m: bool,
    disable_1m: bool,
    max_context: Option<u64>,
) -> Option<u64> {
    let m = model.to_ascii_lowercase();
    if m.is_empty() {
        return None;
    }
    let one_m = (one_m || m.contains("[1m]")) && !disable_1m;
    let Some(c) = claude_model(&m) else {
        return max_context
            .filter(|_| !one_m)
            .or_else(|| (!one_m).then(|| window_of_model(&m)).flatten())
            .or(Some(if disable_1m { 200_000 } else { 1_000_000 }));
    };
    Some(if (c.native_1m() || one_m) && !disable_1m {
        1_000_000
    } else {
        200_000
    })
}

/// `contextWindow` of `model` in Pi's `models.json` (`providers.<name>.models[]`).
pub fn pi_catalog_window(json: &str, provider: &str, model: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(json).ok()?;
    let providers = v.get("providers")?.as_object()?;
    let mut fallback = None;
    for (name, p) in providers {
        for m in p
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if s(m, "id") == model {
                let w = u(m, &["contextWindow"]);
                if w > 0 {
                    if name == provider {
                        return Some(w);
                    }
                    fallback.get_or_insert(w);
                }
            }
        }
    }
    fallback
}

/// `contextWindow` of `model` in Oh My Pi's `models.yml`: a line scan (`id: <model>` … the next
/// `contextWindow: <n>` before the next `id:`), enough for the catalogs fleet writes.
pub fn omp_catalog_window(yaml: &str, model: &str) -> Option<u64> {
    let mut current = false;
    for line in yaml.lines() {
        let t = line.trim().trim_start_matches("- ").trim();
        let unquote = |v: &str| v.trim().trim_matches(['"', '\'']).to_string();
        if let Some(id) = t.strip_prefix("id:") {
            current = unquote(id) == model;
        } else if current && let Some(w) = t.strip_prefix("contextWindow:") {
            return unquote(w).parse().ok();
        }
    }
    None
}

// --- finding a task's session store --------------------------------------------------------------

/// What the tracker knows about one CLI process.
pub struct ProcView<'a> {
    pub proc_root: &'a Path,
    pub pid: u32,
    pub cli: &'a str,
    pub argv: &'a [String],
    pub cwd: String,
    pub started_at: f64,
    pub env: HashMap<String, String>,
}

impl ProcView<'_> {
    /// `path` as the process sees it (its mount namespace), else the same path outside.
    fn path(&self, path: &str) -> PathBuf {
        let inner = self
            .proc_root
            .join(self.pid.to_string())
            .join("root")
            .join(path.trim_start_matches('/'));
        if inner.exists() {
            inner
        } else {
            PathBuf::from(path)
        }
    }

    fn var(&self, k: &str) -> Option<&str> {
        self.env
            .get(k)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn home(&self) -> String {
        self.var("HOME").unwrap_or("/home/agent").to_string()
    }

    fn arg(&self, flags: &[&str]) -> Option<&str> {
        let n = self.argv.len();
        self.argv.iter().enumerate().find_map(|(i, a)| {
            for f in flags {
                if a == f && i + 1 < n {
                    return Some(self.argv[i + 1].as_str());
                }
                if let Some(v) = a.strip_prefix(&format!("{f}=")) {
                    return Some(v);
                }
            }
            None
        })
    }

    /// Open files of the process whose target ends with `suffix` (path as seen by the process).
    fn open_file(&self, pred: impl Fn(&str) -> bool) -> Option<String> {
        let fds = std::fs::read_dir(self.proc_root.join(format!("{}/fd", self.pid))).ok()?;
        let mut best: Option<String> = None;
        for fd in fds.flatten() {
            if let Ok(t) = std::fs::read_link(fd.path()) {
                let t = t.to_string_lossy().into_owned();
                if pred(&t) && best.as_ref().is_none_or(|b| t > *b) {
                    best = Some(t);
                }
            }
        }
        best
    }
}

fn mtime(p: &Path) -> Option<f64> {
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(m.duration_since(UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Newest `*.jsonl` below `dir` (up to `depth` levels) changed since `since`, accepted by `ok`.
fn newest_jsonl(
    dir: &Path,
    depth: usize,
    since: f64,
    ok: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let mut found: Vec<(f64, PathBuf)> = vec![];
    fn walk(dir: &Path, depth: usize, since: f64, out: &mut Vec<(f64, PathBuf)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() && depth > 0 {
                walk(&p, depth - 1, since, out);
            } else if ft.is_file()
                && p.extension().is_some_and(|x| x == "jsonl")
                && let Some(m) = mtime(&p)
                && m >= since
            {
                out.push((m, p));
            }
        }
    }
    walk(dir, depth, since, &mut found);
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.into_iter().map(|(_, p)| p).find(|p| ok(p))
}

/// Claude Code's project directory name for a cwd (Multica: `encodeClaudeCwd`).
pub fn claude_slug(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The session source of a CLI process: (cli kind, file).
pub fn locate(v: &ProcView) -> Option<PathBuf> {
    // a session may have started a little before the CLI process we see (resume)
    let since = v.started_at - 5.0;
    match v.cli {
        "claude" => {
            let cfg = v
                .var("CLAUDE_CONFIG_DIR")
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}/.claude", v.home()));
            let dir = v.path(&format!("{cfg}/projects/{}", claude_slug(&v.cwd)));
            if let Some(id) = v.arg(&["--resume", "-r", "--session-id"]) {
                let p = dir.join(format!("{id}.jsonl"));
                if mtime(&p).is_some_and(|m| m >= since) {
                    return Some(p);
                }
            }
            newest_jsonl(&dir, 0, since, &|_| true)
        }
        "codex" => {
            if let Some(f) = v.open_file(|t| t.contains("rollout-") && t.ends_with(".jsonl")) {
                return Some(v.path(&f));
            }
            let home = v
                .var("CODEX_HOME")
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}/.codex", v.home()));
            let dir = v.path(&format!("{home}/sessions"));
            let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
            newest_jsonl(&dir, 4, since, &|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"))
            })
        }
        "pi" | "omp" => {
            if let Some(f) = v.arg(&["--session"]).filter(|f| f.starts_with('/')) {
                let p = v.path(f);
                if p.is_file() {
                    return Some(p);
                }
            }
            let (var, agent_var, dir) = if v.cli == "pi" {
                (
                    "PI_CODING_AGENT_SESSION_DIR",
                    "PI_CODING_AGENT_DIR",
                    ".pi/agent",
                )
            } else {
                ("OMP_SESSION_DIR", "OMP_CODING_AGENT_DIR", ".omp/agent")
            };
            let dir = v
                .arg(&["--session-dir"])
                .or_else(|| v.var(var))
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let agent = v
                        .var(agent_var)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{}/{dir}", v.home()));
                    format!("{agent}/sessions")
                });
            let cwd = v.cwd.clone();
            newest_jsonl(&v.path(&dir), 2, since, &move |p| {
                pi_session_cwd(p).is_none_or(|c| c == cwd)
            })
        }
        _ => None,
    }
}

/// Reads `source` for a CLI and fills the window from catalogs and the fallback table.
pub fn read(v: &ProcView, source: &Path) -> Option<Reading> {
    let mut model_arg = v.arg(&["--model", "-m"]).unwrap_or_default().to_string();
    if v.cli == "claude" && model_arg.is_empty() {
        model_arg = v.var("ANTHROPIC_MODEL").unwrap_or_default().to_string();
    }
    let mut r = match v.cli {
        "claude" => {
            let mut r = read_claude(source)?;
            let disable_1m = v
                .var("CLAUDE_CODE_DISABLE_1M_CONTEXT")
                .is_some_and(|x| !matches!(x, "0" | "false"));
            let max_context = v
                .var("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .and_then(|x| x.trim().parse().ok())
                .filter(|n| *n > 0);
            let one_m = model_arg.to_ascii_lowercase().contains("[1m]");
            let model = if r.model.is_empty() {
                &model_arg
            } else {
                &r.model
            };
            r.window = claude_code_window(model, one_m, disable_1m, max_context);
            r
        }
        "codex" => read_codex(source)?,
        "pi" | "omp" => read_pi(source)?,
        _ => return None,
    };
    if r.window.is_none() {
        let catalog = match v.cli {
            "pi" => std::fs::read_to_string(v.path(&format!("{}/.pi/agent/models.json", v.home())))
                .ok()
                .and_then(|j| pi_catalog_window(&j, &r.provider, &r.model)),
            "omp" => {
                std::fs::read_to_string(v.path(&format!("{}/.omp/agent/models.yml", v.home())))
                    .ok()
                    .and_then(|y| omp_catalog_window(&y, &r.model))
            }
            _ => None,
        };
        r.window = catalog
            .or_else(|| window_of_model(&model_arg).filter(|_| model_arg.contains("[1m]")))
            .or_else(|| window_of_model(&r.model))
            .or_else(|| window_of_model(&model_arg));
    }
    // a context larger than the known window means a bigger variant (Claude 1M)
    if let Some(w) = r.window
        && r.used > w
    {
        r.window = (v.cli == "claude")
            .then_some(1_000_000)
            .filter(|w| r.used <= *w);
    }
    Some(r)
}

/// `KEY=VALUE\0…` of `/proc/<pid>/environ`.
pub fn parse_environ(raw: &[u8]) -> HashMap<String, String> {
    raw.split(|b| *b == 0)
        .filter_map(|kv| {
            let kv = String::from_utf8_lossy(kv);
            let (k, v) = kv.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

// --- tracker ---------------------------------------------------------------------------------------

/// Size and mtime of a source (and of an SQLite `-wal` next to it).
type Stamp = (u64, Option<SystemTime>, u64, Option<SystemTime>);

fn stamp(p: &Path) -> Stamp {
    let m = |p: &Path| {
        std::fs::metadata(p)
            .map(|m| (m.len(), m.modified().ok()))
            .unwrap_or((0, None))
    };
    let (a, b) = m(p);
    let mut wal = p.as_os_str().to_owned();
    wal.push("-wal");
    let (c, d) = m(Path::new(&wal));
    (a, b, c, d)
}

#[derive(Default)]
struct Run {
    history: Vec<Point>,
    compactions: u32,
}

/// Readings cache and per-task histories.
pub struct Tracker {
    /// Minimum seconds between two history points of a task.
    pub every: f64,
    cache: Mutex<HashMap<PathBuf, (Stamp, Option<Reading>)>>,
    runs: Mutex<HashMap<(u32, u64), Run>>,
}

impl Default for Tracker {
    fn default() -> Self {
        Self {
            every: 10.0,
            cache: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
        }
    }
}

impl Tracker {
    fn reading(&self, v: &ProcView) -> Option<(Reading, f64)> {
        let source = locate(v)?;
        let st = stamp(&source);
        let updated = mtime(&source).unwrap_or_default();
        if let Some((s, r)) = self.cache.lock().expect("context lock").get(&source)
            && *s == st
        {
            return r.clone().map(|r| (r, updated));
        }
        let r = read(v, &source);
        self.cache
            .lock()
            .expect("context lock")
            .insert(source, (st, r.clone()));
        r.map(|r| (r, updated))
    }

    /// Sets `context` of every task and records its history; forgets tasks that ended.
    pub fn observe(
        &self,
        tasks: &mut [Task],
        procs: &HashMap<u32, Proc>,
        proc_root: &Path,
        now: f64,
    ) {
        let mut live = vec![];
        for t in tasks.iter_mut() {
            let key = (t.pid, t.started_at.to_bits());
            live.push(key);
            let argv = procs.get(&t.pid).map(|p| p.argv.as_slice()).unwrap_or(&[]);
            let dir = proc_root.join(t.pid.to_string());
            let view = ProcView {
                proc_root,
                pid: t.pid,
                cli: &t.cli,
                argv,
                cwd: std::fs::read_link(dir.join("cwd"))
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                started_at: t.started_at,
                env: std::fs::read(dir.join("environ"))
                    .map(|r| parse_environ(&r))
                    .unwrap_or_default(),
            };
            let Some((r, updated)) = self.reading(&view) else {
                continue;
            };
            let mut runs = self.runs.lock().expect("context lock");
            let run = runs.entry(key).or_default();
            let last = run.history.last().cloned();
            if last.as_ref().is_none_or(|l| now - l.t >= self.every) {
                if let Some(l) = &last
                    && r.used * 3 < l.used * 2
                {
                    run.compactions += 1;
                }
                if run.history.len() >= HISTORY {
                    run.history = run.history.iter().step_by(2).cloned().collect();
                }
                run.history.push(Point {
                    t: now,
                    used: r.used,
                });
            } else if let Some(l) = run.history.last_mut() {
                l.used = r.used;
            }
            t.context = Some(Context {
                used: r.used,
                window: r.window,
                model: r.model,
                updated_at: updated,
                compactions: run.compactions,
                history: run.history.clone(),
            });
        }
        self.runs
            .lock()
            .expect("context lock")
            .retain(|k, _| live.contains(k));
        let cutoff = SystemTime::now() - std::time::Duration::from_secs(3600);
        self.cache
            .lock()
            .expect("context lock")
            .retain(|_, (s, _)| s.1.is_some_and(|m| m > cutoff));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, body: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn claude_uses_the_newest_main_thread_usage() {
        let d = tempfile::tempdir().unwrap();
        let p = write(
            d.path(),
            "s.jsonl",
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"hi"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"claude-opus-4-5","usage":{"input_tokens":3,"cache_read_input_tokens":40000,"cache_creation_input_tokens":2000,"output_tokens":500}}}"#,
                "\n",
                r#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-haiku","usage":{"input_tokens":99999}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"<synthetic>","usage":{"input_tokens":0}}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":"tool result"}}"#,
                "\n"
            ),
        );
        let r = read_claude(&p).unwrap();
        assert_eq!((r.used, r.model.as_str()), (42_503, "claude-opus-4-5"));
    }

    #[test]
    fn codex_reads_last_token_count_and_window() {
        let d = tempfile::tempdir().unwrap();
        let p = write(
            d.path(),
            "rollout-1.jsonl",
            concat!(
                r#"{"type":"session_meta","payload":{"cwd":"/w"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"model":"gpt-5-codex"}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"output_tokens":10,"total_tokens":1010},"model_context_window":272000}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50000,"cached_input_tokens":40000,"output_tokens":700,"total_tokens":50700},"model_context_window":272000}}}"#,
                "\n",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#,
                "\n"
            ),
        );
        let r = read_codex(&p).unwrap();
        assert_eq!(
            (r.used, r.window, r.model.as_str()),
            (50_700, Some(272_000), "gpt-5-codex")
        );
    }

    #[test]
    fn pi_reads_assistant_usage() {
        let d = tempfile::tempdir().unwrap();
        let p = write(
            d.path(),
            "s.jsonl",
            concat!(
                r#"{"type":"session","cwd":"/w"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","provider":"zai","model":"glm-4.6","usage":{"input":100,"output":20,"cacheRead":30000,"cacheWrite":0}}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"toolResult","content":[]}}"#,
                "\n"
            ),
        );
        let r = read_pi(&p).unwrap();
        assert_eq!(
            (r.used, r.model.as_str(), r.provider.as_str()),
            (30_120, "glm-4.6", "zai")
        );
        assert_eq!(pi_session_cwd(&p).as_deref(), Some("/w"));
    }

    #[test]
    fn windows_from_catalogs_and_table() {
        let pi = r#"{"providers":{"a":{"models":[{"id":"m","contextWindow":64000}]},"b":{"models":[{"id":"m","contextWindow":128000}]}}}"#;
        assert_eq!(pi_catalog_window(pi, "b", "m"), Some(128_000));
        assert_eq!(pi_catalog_window(pi, "x", "m"), Some(64_000));
        assert_eq!(pi_catalog_window(pi, "a", "n"), None);
        let yml = "providers:\n  shared:\n    models:\n      - id: other\n        contextWindow: 1\n      - id: \"m\"\n        name: M\n        contextWindow: 131072\n";
        assert_eq!(omp_catalog_window(yml, "m"), Some(131_072));
        assert_eq!(omp_catalog_window(yml, "x"), None);
        assert_eq!(window_of_model("claude-sonnet-4-5"), Some(200_000));
        assert_eq!(window_of_model("opus[1m]"), Some(1_000_000));
        assert_eq!(window_of_model("something-new"), None);
    }

    #[test]
    fn claude_models_are_recognized() {
        let c = |m: &str| claude_model(m).map(|c| (c.family, c.version));
        assert_eq!(c("claude-opus-5-5"), Some(("opus", Some((5, 5)))));
        assert_eq!(c("claude-opus-5"), Some(("opus", Some((5, 0)))));
        assert_eq!(c("claude-opus-4-20250514"), Some(("opus", Some((4, 0)))));
        assert_eq!(
            c("claude-sonnet-4-5@20250929"),
            Some(("sonnet", Some((4, 5))))
        );
        assert_eq!(
            c("us.anthropic.claude-opus-4-8"),
            Some(("opus", Some((4, 8))))
        );
        assert_eq!(
            c("claude-3-5-sonnet-20241022"),
            Some(("sonnet", Some((3, 5))))
        );
        assert_eq!(c("claude-fable-5-2[1m]"), Some(("fable", Some((5, 2)))));
        assert_eq!(c("sonnet[1m]"), Some(("sonnet", None)));
        assert_eq!(c("best"), Some(("opus", None)));
        assert_eq!(c("glm-4.6"), None);
        assert_eq!(c("my-gateway-opus"), None);
    }

    #[test]
    fn claude_code_windows() {
        let w = |m: &str| claude_code_window(m, false, false, None);
        // native 1M: no [1m] needed
        for m in [
            "claude-opus-5-5",
            "claude-opus-4-7",
            "claude-sonnet-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "opus",
            "haiku",
        ] {
            assert_eq!(w(m), Some(1_000_000), "{m}");
        }
        // 200k unless [1m]
        for m in [
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5",
            "claude-opus-4-5",
        ] {
            assert_eq!(w(m), Some(200_000), "{m}");
        }
        assert_eq!(w("claude-opus-4-6[1m]"), Some(1_000_000));
        assert_eq!(
            claude_code_window("claude-opus-4-6", true, false, None),
            Some(1_000_000)
        );
        // CLAUDE_CODE_DISABLE_1M_CONTEXT: 200k for all
        assert_eq!(
            claude_code_window("claude-opus-5-5[1m]", true, true, None),
            Some(200_000)
        );
        // unrecognized IDs: CLAUDE_CODE_MAX_CONTEXT_TOKENS, the known window, else 1M
        assert_eq!(
            claude_code_window("my-gateway-opus", false, false, Some(400_000)),
            Some(400_000)
        );
        assert_eq!(w("glm-4.6"), Some(200_000));
        assert_eq!(w("my-gateway-opus"), Some(1_000_000));
        assert_eq!(w(""), None);
        // the Messages API window (other CLIs): Opus / Sonnet 4.6 are 1M there
        assert_eq!(window_of_model("claude-opus-4-6"), Some(1_000_000));
        assert_eq!(window_of_model("claude-opus-5-5"), Some(1_000_000));
        assert_eq!(window_of_model("claude-haiku-4-5"), Some(200_000));
    }

    #[test]
    fn claude_task_on_a_1m_model_reports_1m() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let proc_root = d.path().join("proc");
        for (pid, env) in [(40, ""), (41, " CLAUDE_CODE_DISABLE_1M_CONTEXT=1")] {
            let cwd = d.path().join(format!("w{pid}"));
            std::fs::create_dir_all(&cwd).unwrap();
            let slug = claude_slug(&cwd.to_string_lossy());
            write(
                &home,
                &format!(".claude/projects/{slug}/a.jsonl"),
                r#"{"type":"assistant","message":{"model":"claude-opus-5-5","usage":{"input_tokens":50000}}}"#,
            );
            proc_with(
                &proc_root,
                pid,
                &cwd,
                &format!("HOME={}{env}", home.display()),
            );
        }
        let tr = Tracker::default();
        let mut tasks = vec![task(40, "claude"), task(41, "claude")];
        tr.observe(&mut tasks, &HashMap::new(), &proc_root, 100.0);
        let window = |i: usize| tasks[i].context.as_ref().unwrap().window;
        assert_eq!((window(0), window(1)), (Some(1_000_000), Some(200_000)));
    }

    fn proc_with(root: &Path, pid: u32, cwd: &Path, env: &str) {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(cwd, dir.join("cwd")).unwrap();
        std::fs::write(dir.join("environ"), env.replace(' ', "\0")).unwrap();
    }

    fn task(pid: u32, cli: &str) -> Task {
        Task {
            pid,
            cli: cli.into(),
            started_at: 0.0,
            ..Default::default()
        }
    }

    #[test]
    fn tracker_finds_sessions_and_keeps_history() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let cwd = d.path().join("ws/t/workdir");
        std::fs::create_dir_all(&cwd).unwrap();
        let proc_root = d.path().join("proc");
        proc_with(
            &proc_root,
            10,
            &cwd,
            &format!("HOME={} X=1", home.display()),
        );
        let slug = claude_slug(&cwd.to_string_lossy());
        let line = |n: u64| {
            format!(
                "{{\"type\":\"assistant\",\"message\":{{\"model\":\"claude-opus-4-5\",\"usage\":{{\"input_tokens\":{n}}}}}}}\n"
            )
        };
        let session = write(
            &home,
            &format!(".claude/projects/{slug}/a.jsonl"),
            &line(90_000),
        );
        // a pi task of another cwd does not see this pi session
        proc_with(
            &proc_root,
            20,
            d.path(),
            &format!("HOME={}", home.display()),
        );
        write(
            &home,
            ".pi/agent/sessions/--w--/s.jsonl",
            "{\"type\":\"session\",\"cwd\":\"/elsewhere\"}\n{\"message\":{\"role\":\"assistant\",\"model\":\"m\",\"usage\":{\"totalTokens\":5}}}\n",
        );
        let procs = HashMap::from([(
            10,
            Proc {
                argv: vec!["claude".into(), "--model".into(), "opus".into()],
                ..Default::default()
            },
        )]);
        let tr = Tracker::default();
        let mut tasks = vec![task(10, "claude"), task(20, "pi")];
        tr.observe(&mut tasks, &procs, &proc_root, 100.0);
        let c = tasks[0].context.clone().unwrap();
        assert_eq!(
            (c.used, c.window, c.compactions),
            (90_000, Some(200_000), 0)
        );
        assert_eq!(tasks[1].context, None);

        // compaction: much smaller context later, recorded as a new point
        std::fs::write(&session, line(2_000)).unwrap();
        let mut tasks = vec![task(10, "claude")];
        tr.observe(&mut tasks, &procs, &proc_root, 115.0);
        let c = tasks[0].context.clone().unwrap();
        assert_eq!(
            c.history.iter().map(|p| p.used).collect::<Vec<_>>(),
            [90_000, 2_000]
        );
        assert_eq!(c.compactions, 1);

        // more than 200k on a Claude model: the 1M window
        std::fs::write(&session, line(300_000)).unwrap();
        let mut tasks = vec![task(10, "claude")];
        tr.observe(&mut tasks, &procs, &proc_root, 118.0);
        let c = tasks[0].context.clone().unwrap();
        assert_eq!(
            (c.used, c.window, c.history.len()),
            (300_000, Some(1_000_000), 2)
        );

        // the task ended: its history is gone
        tr.observe(&mut [], &procs, &proc_root, 130.0);
        assert!(tr.runs.lock().unwrap().is_empty());
    }

    #[test]
    fn history_halves_when_full() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let proc_root = d.path().join("proc");
        proc_with(
            &proc_root,
            30,
            d.path(),
            &format!("CODEX_HOME={}/c", home.display()),
        );
        let p = write(
            &home,
            "c/sessions/2026/12/19/rollout-x.jsonl",
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":7},"model_context_window":100}}}"#,
        );
        assert!(p.exists());
        let tr = Tracker::default();
        for i in 0..(HISTORY + 1) {
            let mut tasks = vec![task(30, "codex")];
            tr.observe(&mut tasks, &HashMap::new(), &proc_root, i as f64 * 10.0);
            if i == HISTORY {
                let h = tasks[0].context.clone().unwrap().history;
                assert_eq!(h.len(), HISTORY / 2 + 1);
                assert_eq!(h.last().unwrap().t, HISTORY as f64 * 10.0);
            }
        }
    }

    #[test]
    fn environ_and_args() {
        let env = parse_environ(b"HOME=/h\0A=b=c\0\0");
        assert_eq!(env["A"], "b=c");
        let argv: Vec<String> = ["pi", "--session-dir=/s", "-r", "x"]
            .map(String::from)
            .into();
        let v = ProcView {
            proc_root: Path::new("/nonexistent"),
            pid: 1,
            cli: "pi",
            argv: &argv,
            cwd: String::new(),
            started_at: 0.0,
            env,
        };
        assert_eq!(v.arg(&["--session-dir"]), Some("/s"));
        assert_eq!(v.arg(&["--resume", "-r"]), Some("x"));
        assert_eq!(v.home(), "/h");
    }
}
