//! Session handoff between agents of one Multica issue, on one machine or across the account's
//! machines through the shared ReadWriteMany handoff store (HOME-44 / HOME-51).
//!
//! `agent-sandbox` runs `fleet-agent handoff` before every task with an issue and once more after
//! the CLI exits (`--mode=push`). Runs are immutable records under
//! `<dir>/ledger/<workspace>/<issue>/<task>.json`; task end also stores the redacted OmniSession
//! bundle, transcript and repo snapshots. Task start decides for the target CLI:
//! - same machine, same agent and CLI: no handoff (native resume / cold-resume guard);
//! - direct (context <= threshold): OmniSession materialises a native target session;
//! - indirect: digest in `handoff/HANDOFF.md` + `handoff/transcript.md` + `fleet-history`.
//!
//! Errors never fail a task.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::clock;
use crate::omni;

const MAX_RUNS_DEFAULT: usize = 50;
const RETENTION_DEFAULT_SECS: u64 = 14 * 86_400;
const MAX_MESSAGES: usize = 40;
const MAX_CHARS: usize = 1500;
const DIGEST_CHARS: usize = 80_000;
const MAX_TAIL_BYTES: u64 = 8 << 20;
const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
const MARKER: &str = "<!-- fleet-handoff -->";
const DIRECT_DEFAULT_TOKENS: u64 = 150_000;

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,128}$").unwrap());
static SECRET_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\b(mat|mul|ghp|gho|ghs|ghu|github_pat|glpat|xox[abpr]|sk|sk-ant|AKIA)[-_][A-Za-z0-9_\-]{12,}",
        r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=\-]{16,}",
        r#"(?i)\b([A-Z0-9_]*(TOKEN|SECRET|PASSW(OR)?D?|API_?KEY|ACCESS_?KEY|PRIVATE_?KEY|CREDENTIAL)[A-Z0-9_]*)(\s*[=:]\s*)[\"']?[^\s\"']{6,}"#,
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});

fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for (i, rx) in SECRET_RES.iter().enumerate() {
        if i == 2 {
            out = rx
                .replace_all(&out, |caps: &regex::Captures| {
                    format!("{}{}[redacted]", &caps[1], &caps[4])
                })
                .into_owned();
        } else {
            out = rx.replace_all(&out, "[redacted]").into_owned();
        }
    }
    out
}

fn slug(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn opt_string(v: &Option<Map<String, Value>>, key: &str) -> String {
    v.as_ref()
        .and_then(|m| m.get(key))
        .filter(|v| is_truthy(v))
        .map(py_str)
        .unwrap_or_default()
}

fn val_string(v: &Option<Map<String, Value>>, key: &str) -> String {
    let s = opt_string(v, key);
    if s.is_empty() { "None".into() } else { s }
}

fn env_u64(env: &BTreeMap<String, String>, name: &str, default: u64) -> u64 {
    env.get(name)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

#[derive(Default, Debug)]
struct Args {
    mode: String,
    dir: String,
    workspace: String,
    agent: String,
    agent_name: String,
    cli: String,
    task: String,
    task_root: String,
    workdir: String,
    home: String,
    machine: String,
    exit_code: Option<i32>,
    sessions: Vec<String>,
    session_dirs: Vec<String>,
}

fn parse_args(args: &[String]) -> Args {
    let mut a = Args::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if let Some(v) = arg.strip_prefix("--session=") {
            a.sessions.push(v.to_string());
            i += 1;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--session-dir=") {
            a.session_dirs.push(v.to_string());
            i += 1;
            continue;
        }
        let (key, inline) = if let Some(rest) = arg.strip_prefix("--") {
            match rest.split_once('=') {
                Some((k, v)) => (k, Some(v.to_string())),
                None => (rest, None),
            }
        } else {
            i += 1;
            continue;
        };
        let take = |i: &mut usize, inline: Option<String>| -> Option<String> {
            if let Some(v) = inline {
                return Some(v);
            }
            if *i + 1 < args.len() {
                *i += 1;
                return Some(args[*i].clone());
            }
            None
        };
        let value = take(&mut i, inline);
        match key {
            "session" => {
                if let Some(v) = value {
                    a.sessions.push(v);
                }
            }
            "session-dir" => {
                if let Some(v) = value {
                    a.session_dirs.push(v);
                }
            }
            "mode" => a.mode = value.unwrap_or_default(),
            "dir" => a.dir = value.unwrap_or_default(),
            "workspace" => a.workspace = value.unwrap_or_default(),
            "agent" => a.agent = value.unwrap_or_default(),
            "agent-name" => a.agent_name = value.unwrap_or_default(),
            "cli" => a.cli = value.unwrap_or_default(),
            "task" => a.task = value.unwrap_or_default(),
            "task-root" => a.task_root = value.unwrap_or_default(),
            "workdir" => a.workdir = value.unwrap_or_default(),
            "home" => a.home = value.unwrap_or_default(),
            "machine" => a.machine = value.unwrap_or_default(),
            "exit-code" => a.exit_code = value.and_then(|v| v.parse().ok()),
            _ => {}
        }
        i += 1;
    }
    a
}

fn issue_of(task_root: &str, workdir: &str) -> Option<String> {
    let paths = [
        Path::new(workdir)
            .join(".multica")
            .join("daemon_task_context.json"),
        Path::new(task_root).join(".managed_env.json"),
    ];
    for path in paths {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let issue = obj
            .get("issue_id")
            .filter(|v| is_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if ID_RE.is_match(&issue) {
            return Some(issue);
        }
    }
    None
}

fn realpath(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn make_dirs(dir: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| e.to_string())
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        make_dirs(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

fn write_json(path: &Path, v: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    write_atomic(path, text.as_bytes())
}

/// Best-effort append of a handoff failure to the shared store's `errors.jsonl`, so swallowed
/// errors (the task must never fail on handoff) stay diagnosable.
fn record_error(a: &Args, stage: &str, message: &str) {
    if a.dir.is_empty() {
        return;
    }
    let path = Path::new(&a.dir).join("errors.jsonl");
    let line = json!({
        "time": clock::utc_z(clock::now()),
        "workspace": a.workspace,
        "task": a.task,
        "agent": a.agent,
        "cli": a.cli,
        "stage": stage,
        "error": message.chars().take(2000).collect::<String>(),
    });
    let _ = make_dirs(Path::new(&a.dir));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(f, "{}", line)
    };
    if write().is_err() {
        return;
    }
    // Keep the log bounded (truncate to the last ~500 lines when it grows past 1 MiB).
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > 1024 * 1024
        && let Ok(text) = std::fs::read_to_string(&path)
    {
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(500);
        let keep = format!("{}\n", lines[start..].join("\n"));
        let _ = write_atomic(&path, keep.as_bytes());
    }
}

/// Remove stale temporary files left by a timed-out/interrupted export.
fn cleanup_temps(a: &Args) {
    if a.dir.is_empty() {
        return;
    }
    let now = clock::now();
    fn walk(dir: &Path, now: f64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                walk(&p, now);
                continue;
            }
            let is_temp =
                name.starts_with('.') && (name.ends_with(".tmp") || name.starts_with(".tmp"));
            if !is_temp {
                continue;
            }
            let old = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .is_some_and(|t| now - t > 3600.0);
            if old {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    walk(Path::new(&a.dir), now);
}

/// Remove OmniSession's Historical Tool Activity section from a Markdown transcript before
/// building the digest (the full transcript file keeps it).
fn strip_tool_activity(transcript: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in transcript.lines() {
        if line.starts_with("## Historical Tool Activity") {
            skipping = true;
            continue;
        }
        if skipping && line.starts_with("## ") {
            skipping = false;
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

// --- session hints / homes ---------------------------------------------------------------------

fn session_hints(a: &Args, env: &BTreeMap<String, String>) -> Vec<String> {
    let mut hints = Vec::new();
    if a.cli == "claude" {
        hints.push(
            Path::new(&a.home)
                .join(".claude")
                .join("projects")
                .join(slug(&a.workdir))
                .to_string_lossy()
                .into_owned(),
        );
    } else if a.cli == "codex" {
        let codex_home = env
            .get("CODEX_HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{}/.codex", a.home));
        hints.push(
            realpath(&Path::new(&codex_home).join("sessions"))
                .to_string_lossy()
                .into_owned(),
        );
    } else if a.cli == "pi" {
        hints.push(format!("{}/.pi/agent/sessions", a.home));
    } else if a.cli == "omp" {
        hints.push(format!("{}/.omp/agent/sessions", a.home));
    }
    for s in &a.sessions {
        if s.starts_with('/') {
            hints.push(realpath(Path::new(s)).to_string_lossy().into_owned());
        }
    }
    for s in &a.session_dirs {
        if s.starts_with('/') {
            hints.push(realpath(Path::new(s)).to_string_lossy().into_owned());
        }
    }
    hints
}

fn session_env(a: &Args, env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if a.home.is_empty() {
        return out;
    }
    let home = PathBuf::from(&a.home);
    match a.cli.as_str() {
        "claude" => {
            out.insert(
                "CLAUDE_CONFIG_DIR".into(),
                home.join(".claude").to_string_lossy().into_owned(),
            );
        }
        "codex" => {
            out.insert(
                "CODEX_HOME".into(),
                env.get("CODEX_HOME")
                    .filter(|s| !s.is_empty() && Path::new(s).exists())
                    .cloned()
                    .unwrap_or_else(|| home.join(".codex").to_string_lossy().into_owned()),
            );
        }
        "pi" | "omp" => {
            out.extend(omni::home_env(&a.cli, &home));
            // `--session <path>` names the transcript file; `--session-dir <dir>` names its
            // directory. Point OmniSession at the same location the sandboxed CLI uses.
            let dir = a
                .session_dirs
                .iter()
                .find(|s| s.starts_with('/'))
                .cloned()
                .or_else(|| {
                    a.sessions
                        .iter()
                        .find(|s| s.starts_with('/') && Path::new(s).is_file())
                        .and_then(|s| Path::new(s).parent())
                        .map(|p| p.to_string_lossy().into_owned())
                });
            if let Some(dir) = dir {
                if a.cli == "pi" {
                    out.insert("PI_CODING_AGENT_SESSION_DIR".into(), dir);
                } else {
                    out.insert("OMP_SESSION_DIR".into(), dir);
                }
            }
        }
        _ => {}
    }
    out
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, out);
        } else if name.ends_with(".jsonl") && path.is_file() {
            out.push(path);
        }
    }
}

fn newest_local_session(hints: &[String], since: Option<f64>) -> Option<String> {
    let mut files: Vec<PathBuf> = Vec::new();
    for h in hints {
        let path = Path::new(h);
        if path.is_file() {
            files.push(path.to_path_buf());
        } else if path.is_dir() {
            collect_jsonl(path, &mut files);
        }
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for f in files {
        let Ok(meta) = std::fs::metadata(&f) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if let Some(since) = since {
            let mtime_secs = mtime
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if mtime_secs + 5.0 < since {
                continue;
            }
        }
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, f));
        }
    }
    best.map(|(_, f)| f.to_string_lossy().into_owned())
}

// --- old transcript parser (same-machine fallback) ---------------------------------------------

fn read_tail(path: &str) -> Result<Vec<Value>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let start = size.saturating_sub(MAX_TAIL_BYTES);
    use std::io::{Seek, SeekFrom};
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    f.read_to_end(&mut data).map_err(|e| e.to_string())?;
    let mut lines: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
    if size > MAX_TAIL_BYTES && !lines.is_empty() {
        lines.remove(0);
    }
    let mut out = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) {
            out.push(Value::Object(obj));
        }
    }
    Ok(out)
}

fn text_of(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let mut parts = Vec::new();
    if let Some(arr) = content.as_array() {
        for p in arr {
            let Some(p) = p.as_object() else {
                continue;
            };
            if let Some(t) = p.get("type").and_then(Value::as_str)
                && matches!(t, "text" | "input_text" | "output_text")
                && p.get("text").is_some_and(is_truthy)
            {
                parts.push(py_str(p.get("text").unwrap()));
            }
        }
    }
    parts.join("\n")
}

fn tools_of(content: &Value, payload: &Map<String, Value>) -> Vec<(String, Map<String, Value>)> {
    let mut calls = Vec::new();
    if let Some(arr) = content.as_array() {
        for p in arr {
            let Some(p) = p.as_object() else {
                continue;
            };
            if let Some(t) = p.get("type").and_then(Value::as_str)
                && matches!(t, "tool_use" | "toolCall" | "tool_call")
            {
                let args = p
                    .get("input")
                    .filter(|v| is_truthy(v))
                    .or_else(|| p.get("arguments").filter(|v| is_truthy(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let name = p
                    .get("name")
                    .filter(|v| is_truthy(v))
                    .map(py_str)
                    .unwrap_or_else(|| "tool".into());
                let args = args.as_object().cloned().unwrap_or_default();
                calls.push((name, args));
            }
        }
    }
    if let Some(t) = payload.get("type").and_then(Value::as_str)
        && matches!(t, "function_call" | "custom_tool_call")
    {
        let raw = payload
            .get("arguments")
            .filter(|v| is_truthy(v))
            .or_else(|| payload.get("input").filter(|v| is_truthy(v)))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let args = if let Some(s) = raw.as_str() {
            match serde_json::from_str::<Value>(s) {
                Ok(v) => v.as_object().cloned().unwrap_or_default(),
                Err(_) => {
                    let mut m = Map::new();
                    m.insert("input".into(), Value::String(s.to_string()));
                    m
                }
            }
        } else {
            raw.as_object().cloned().unwrap_or_default()
        };
        let name = payload
            .get("name")
            .filter(|v| is_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "tool".into());
        calls.push((name, args));
    }
    calls
}

type Session = (Vec<(String, String)>, Vec<String>);

fn parse_session(path: &str) -> Result<Session, String> {
    let mut messages = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for obj in read_tail(path)? {
        let Some(obj_map) = obj.as_object() else {
            continue;
        };
        let mut payload = obj_map
            .get("payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let message = obj_map
            .get("message")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .cloned();
        let msg: Map<String, Value> = if let Some(m) = message {
            m
        } else if !payload.is_empty() {
            payload.clone()
        } else {
            obj_map.clone()
        };
        if payload.is_empty() {
            payload = Map::new();
        }
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg.get("content").cloned().unwrap_or(Value::Null);
        for (name, args) in tools_of(&content, &payload) {
            let target = ["file_path", "path", "notebook_path"]
                .iter()
                .find_map(|k| args.get(*k).and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let lower = name.to_lowercase();
            if !target.is_empty()
                && ["edit", "write", "patch", "create"]
                    .iter()
                    .any(|w| lower.contains(w))
                && !files.contains(&target)
            {
                files.push(target.clone());
            }
            let summary = if !target.is_empty() {
                target.clone()
            } else {
                ["command", "cmd", "input"]
                    .iter()
                    .find_map(|k| args.get(*k).filter(|v| is_truthy(v)).map(py_str))
                    .unwrap_or_default()
            };
            let summary: String = summary.chars().take(200).collect();
            let line = format!("{name}: {summary}")
                .trim_end_matches([':', ' '])
                .to_string();
            messages.push(("tool".into(), line));
        }
        if role == "user" || role == "assistant" {
            let text = text_of(&content);
            let text = text.trim();
            if !text.is_empty()
                && !text.starts_with("<environment_context>")
                && !text.starts_with("<user_instructions>")
                && !text.starts_with("# AGENTS.md")
            {
                messages.push((role.to_string(), text.to_string()));
            }
        }
    }
    Ok((messages, files))
}

// --- git snapshots -----------------------------------------------------------------------------

fn git_output(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn work_repos(workdir: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(workdir) else {
        return Vec::new();
    };
    let mut repos: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.join(".git").exists())
        .collect();
    repos.sort();
    repos.truncate(10);
    repos
}

fn git_lines(workdir: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for repo in work_repos(workdir) {
        let branch = git_output(&repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let dirty = git_output(
            &repo,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .map(|s| s.lines().count())
        .unwrap_or(0);
        let state = if dirty > 0 {
            format!("{dirty} uncommitted change(s)")
        } else {
            "clean".into()
        };
        let branch = if branch.is_empty() { "?" } else { &branch };
        lines.push(format!(
            "- `{}`: branch `{branch}`, {state}",
            repo.to_string_lossy()
        ));
    }
    lines
}

/// `git diff --binary HEAD` including untracked files, using a temporary copy of the index so the
/// repository itself is never modified.
fn repo_patch(repo: &Path) -> String {
    let raw = git_output(repo, &["rev-parse", "--git-path", "index"]).unwrap_or_default();
    let raw = raw.trim();
    let src = if raw.is_empty() {
        PathBuf::new()
    } else if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        repo.join(raw)
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "fleet-handoff-index-{}-{stamp}",
        std::process::id()
    ));
    if src.is_file() {
        if std::fs::copy(&src, &tmp).is_err() {
            return git_output(repo, &["diff", "--binary", "HEAD"]).unwrap_or_default();
        }
    } else if std::fs::write(&tmp, b"").is_err() {
        return git_output(repo, &["diff", "--binary", "HEAD"]).unwrap_or_default();
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_INDEX_FILE", &tmp)
        .args(["add", "-N", "--", "."])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_INDEX_FILE", &tmp)
        .args(["diff", "--binary", "HEAD"])
        .output();
    let _ = std::fs::remove_file(&tmp);
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => git_output(repo, &["diff", "--binary", "HEAD"]).unwrap_or_default(),
    }
}

/// Stores uncommitted patches and unpushed commit bundles for the workdir repos.
fn snapshot_repos(a: &Args, issue: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let base_rel = format!("repos/{}/{}/{}", a.workspace, issue, a.task);
    for (idx, repo) in work_repos(&a.workdir).into_iter().enumerate() {
        let name = repo
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("repo{idx}"));
        let branch = git_output(&repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let head = git_output(&repo, &["rev-parse", "HEAD"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let status = git_output(
            &repo,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .unwrap_or_default();
        let dirty = status.lines().count();
        let remote = git_output(&repo, &["remote", "get-url", "origin"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let mut patch_rel = Value::Null;
        let patch = repo_patch(&repo);
        if !patch.trim().is_empty() {
            let rel = format!("{base_rel}/{idx}.patch");
            if write_atomic(&Path::new(&a.dir).join(&rel), patch.as_bytes()).is_ok() {
                patch_rel = Value::String(rel);
            }
        }
        let mut bundle_rel = Value::Null;
        // Bundle only when the repository has commits not reachable from a remote.
        let unpushed =
            git_output(&repo, &["rev-list", "--all", "--not", "--remotes"]).unwrap_or_default();
        if !unpushed.trim().is_empty() {
            let rel = format!("{base_rel}/{idx}.bundle");
            let dest = Path::new(&a.dir).join(&rel);
            if let Some(parent) = dest.parent() {
                let _ = make_dirs(parent);
            }
            let tmp = dest.with_file_name(format!(".{idx}.bundle.tmp"));
            let _ = std::fs::remove_file(&tmp);
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["bundle", "create"])
                .arg(&tmp)
                .arg("--all")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
                if size > 0 && size <= MAX_BUNDLE_BYTES {
                    if std::fs::rename(&tmp, &dest).is_ok() {
                        bundle_rel = Value::String(rel);
                    }
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
        out.push(json!({
            "index": idx,
            "name": name,
            "path": repo.to_string_lossy(),
            "branch": branch,
            "head": head,
            "remote": remote,
            "dirty": dirty,
            "patch": patch_rel,
            "bundle": bundle_rel,
        }));
    }
    out
}

fn materialize_repos(a: &Args, pred: &Map<String, Value>, out_dir: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(repos) = pred.get("repos").and_then(Value::as_array) else {
        return notes;
    };
    for repo in repos {
        let Some(obj) = repo.as_object() else {
            continue;
        };
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("repo");
        let dest = out_dir.join("predecessor").join(name);
        let rel_join = |rel: &str| Path::new(&a.dir).join(rel);
        let bundle = obj
            .get("bundle")
            .and_then(Value::as_str)
            .map(rel_join)
            .filter(|p| p.is_file());
        let patch = obj
            .get("patch")
            .and_then(Value::as_str)
            .map(rel_join)
            .filter(|p| p.is_file());
        let mut ok = false;
        if let Some(bundle) = &bundle {
            let _ = std::fs::remove_dir_all(&dest);
            if Command::new("git")
                .args(["clone", "-q"])
                .arg(bundle)
                .arg(&dest)
                .status()
                .is_ok_and(|s| s.success())
            {
                ok = true;
                if let Some(patch) = &patch {
                    let applied = Command::new("git")
                        .arg("-C")
                        .arg(&dest)
                        .args(["apply", "--binary"])
                        .arg(patch)
                        .status()
                        .is_ok_and(|s| s.success());
                    if !applied {
                        notes.push(format!(
                            "Predecessor repo `{name}` cloned from bundle, but its working-tree patch did not apply cleanly (saved at `{}`).",
                            patch.to_string_lossy()
                        ));
                    }
                }
            }
        }
        if !ok {
            if patch.is_some() || bundle.is_some() {
                let _ = make_dirs(&dest);
                if let Some(patch) = &patch
                    && std::fs::copy(patch, dest.join("predecessor.patch")).is_err()
                {
                    notes.push(format!(
                        "Could not copy the patch of predecessor repo `{name}`."
                    ));
                }
                if let Some(bundle) = &bundle {
                    let _ = std::fs::copy(bundle, dest.join("predecessor.bundle"));
                }
                notes.push(format!(
                    "Predecessor repo `{name}` snapshot copied to `{}` (branch `{}`, commit `{}`).",
                    dest.to_string_lossy(),
                    obj.get("branch").and_then(Value::as_str).unwrap_or("?"),
                    obj.get("head").and_then(Value::as_str).unwrap_or("?")
                ));
            } else {
                let remote = obj.get("remote").and_then(Value::as_str).unwrap_or("");
                notes.push(format!(
                    "Predecessor repo `{name}` had no local diff or unpushed commits; use `multica repo checkout {remote} --ref {}` (commit `{}`).",
                    obj.get("branch").and_then(Value::as_str).unwrap_or("?"),
                    obj.get("head").and_then(Value::as_str).unwrap_or("?")
                ));
            }
        } else {
            notes.push(format!(
                "Predecessor repo `{name}` materialised as a copy at `{}` (branch `{}`, commit `{}`).",
                dest.to_string_lossy(),
                obj.get("branch").and_then(Value::as_str).unwrap_or("?"),
                obj.get("head").and_then(Value::as_str).unwrap_or("?")
            ));
        }
    }
    notes
}

// --- shared ledger -----------------------------------------------------------------------------

fn issue_dir(a: &Args, issue: &str) -> PathBuf {
    Path::new(&a.dir)
        .join("ledger")
        .join(&a.workspace)
        .join(issue)
}

fn load_records(a: &Args, issue: &str) -> Vec<(PathBuf, Map<String, Value>)> {
    let dir = issue_dir(a, issue);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        rows.push((path, obj));
    }
    rows.sort_by(|a, b| {
        let ea =
            a.1.get("started_epoch")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
        let eb =
            b.1.get("started_epoch")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
        eb.partial_cmp(&ea).unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

fn record_path(a: &Args, issue: &str) -> PathBuf {
    issue_dir(a, issue).join(format!("{}.json", a.task))
}

fn base_record(a: &Args, env: &BTreeMap<String, String>, now: f64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("agent_id".into(), json!(a.agent));
    m.insert("agent_name".into(), json!(a.agent_name));
    m.insert("cli".into(), json!(a.cli));
    m.insert("task_id".into(), json!(a.task));
    m.insert("task_root".into(), json!(a.task_root));
    m.insert("workdir".into(), json!(a.workdir));
    m.insert("home".into(), json!(a.home));
    m.insert("machine".into(), json!(a.machine));
    m.insert("started_at".into(), json!(clock::utc_z(now)));
    m.insert("started_epoch".into(), json!(now));
    m.insert("sessions".into(), json!(session_hints(a, env)));
    m.insert("session_files".into(), json!(a.sessions));
    m.insert("session_dirs".into(), json!(a.session_dirs));
    let mut homes = Map::new();
    for key in [
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "XDG_DATA_HOME",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "OMP_SESSION_DIR",
    ] {
        if let Some(v) = env.get(key).filter(|s| !s.is_empty()) {
            homes.insert(key.into(), json!(v));
        }
    }
    m.insert("homes".into(), Value::Object(homes));
    m
}

fn prune(a: &Args, issue: &str, env: &BTreeMap<String, String>) {
    let max_runs = env_u64(env, "FLEET_HANDOFF_MAX_RUNS", MAX_RUNS_DEFAULT as u64) as usize;
    let retention = env_u64(
        env,
        "FLEET_HANDOFF_RETENTION_SECONDS",
        RETENTION_DEFAULT_SECS,
    ) as f64;
    let now = clock::now();
    let rows = load_records(a, issue);
    let mut removed = 0usize;
    for (idx, (path, obj)) in rows.iter().enumerate() {
        let expired = obj
            .get("started_epoch")
            .and_then(Value::as_f64)
            .is_some_and(|t| retention > 0.0 && now - t > retention);
        let over = idx >= max_runs.max(1);
        if !(expired || over) {
            continue;
        }
        let _ = std::fs::remove_file(path);
        removed += 1;
        if let Some(issue) = Some(issue)
            && let Some(task) = obj.get("task_id").and_then(Value::as_str)
            && ID_RE.is_match(task)
        {
            for rel in ["bundle", "transcript"] {
                if let Some(p) = obj.get(rel).and_then(Value::as_str) {
                    let b = Path::new(&a.dir).join(p);
                    let _ = std::fs::remove_file(&b);
                }
            }
            let repo_dir =
                Path::new(&a.dir).join(format!("repos/{}/{}/{}", a.workspace, issue, task));
            let _ = std::fs::remove_dir_all(repo_dir);
        }
    }
    let _ = removed;
}

// --- task end (push) ---------------------------------------------------------------------------

/// Conservative, consistent token estimate: non-ASCII/code-heavy text can be above 3 chars/token,
/// so round up at 3 chars per token. Used for the direct-handoff threshold instead of raw bytes/4.
fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(3)
}

fn transcript_tokens(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| estimate_tokens(&text))
}

fn local_transcript_body(path: &str) -> String {
    match parse_session(path) {
        Ok((messages, _)) => messages
            .iter()
            .map(|(role, text)| {
                if role == "tool" {
                    format!("- _{}\n", redact(text))
                } else {
                    format!("**{role}:**\n\n{}\n\n", redact(text))
                }
            })
            .collect::<String>(),
        Err(_) => std::fs::read_to_string(path)
            .map(|t| redact(&t))
            .unwrap_or_default(),
    }
}

/// The session files and directories the daemon passed for this task (`--session`,
/// `--session-dir`); unlike a CLI's session store they never hold another task's session.
fn explicit_session_hints(a: &Args) -> Vec<String> {
    a.sessions
        .iter()
        .chain(a.session_dirs.iter())
        .filter(|s| s.starts_with('/'))
        .map(|s| realpath(Path::new(s)).to_string_lossy().into_owned())
        .collect()
}

/// Writes a shared transcript from local session hints when OmniSession did not produce one.
fn write_local_transcript(
    a: &Args,
    env: &BTreeMap<String, String>,
    issue: &str,
    since: Option<f64>,
    record: &mut Map<String, Value>,
) -> bool {
    // Without a start record the task's start time is unknown: only the daemon's own session
    // arguments name this task's session (a CLI's session store also holds the sessions of the
    // agent's other tasks).
    let hints = match since {
        Some(_) => session_hints(a, env),
        None => explicit_session_hints(a),
    };
    let Some(path) = newest_local_session(&hints, since) else {
        return false;
    };
    let body = local_transcript_body(&path);
    if body.trim().is_empty() {
        return false;
    }
    let transcript_rel = format!("transcripts/{}/{}/{}.md", a.workspace, issue, a.task);
    let transcript_abs = Path::new(&a.dir).join(&transcript_rel);
    match write_atomic(&transcript_abs, body.as_bytes()) {
        Ok(()) => {
            record.insert("transcript".into(), json!(transcript_rel));
            record.insert("session_path".into(), json!(path));
            record.insert("context_tokens".into(), json!(estimate_tokens(&body)));
            true
        }
        Err(e) => {
            record_error(a, "transcript-fallback", &e);
            false
        }
    }
}

fn export_artifacts(
    a: &Args,
    env: &BTreeMap<String, String>,
    issue: &str,
    record: &mut Map<String, Value>,
) {
    let since = record.get("started_epoch").and_then(Value::as_f64);
    let saenv = session_env(a, env);
    let cwd = Path::new(&a.workdir);
    let found = match omni::newest_session(&a.cli, &saenv, cwd, since) {
        Ok(v) => v,
        Err(e) => {
            record_error(a, "omni-list", &e);
            None
        }
    };
    let Some((session, source_path)) = found else {
        if !write_local_transcript(a, env, issue, since, record) {
            record_error(
                a,
                "session-missing",
                &format!("no {} session found for this task", a.cli),
            );
        }
        return;
    };
    if let Some(path) = source_path.as_deref() {
        record.insert("session_path".into(), json!(path));
    }
    record.insert("session_ref".into(), json!(session.as_str()));
    let bundle_rel = format!("bundles/{}/{}/{}.omnisession", a.workspace, issue, a.task);
    let bundle_abs = Path::new(&a.dir).join(&bundle_rel);
    if !bundle_abs.exists() {
        let tmp = bundle_abs.with_file_name(format!(
            ".{}.{}.omnisession.tmp",
            a.task,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        match omni::export(&session, &saenv, cwd, &tmp) {
            Ok(()) => match std::fs::rename(&tmp, &bundle_abs) {
                Ok(()) => {
                    record.insert("bundle".into(), json!(bundle_rel));
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    record_error(a, "bundle-rename", &e.to_string());
                }
            },
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                record_error(a, "omni-export", &e);
            }
        }
    }
    let transcript_rel = format!("transcripts/{}/{}/{}.md", a.workspace, issue, a.task);
    let transcript_abs = Path::new(&a.dir).join(&transcript_rel);
    if !transcript_abs.exists() {
        let tmp =
            transcript_abs.with_file_name(format!(".{}.{}.md.tmp", a.task, std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut made = false;
        match omni::markdown(&session, &saenv, cwd, &tmp) {
            Ok(()) => match std::fs::rename(&tmp, &transcript_abs) {
                Ok(()) => made = true,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    record_error(a, "transcript-rename", &e.to_string());
                }
            },
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                record_error(a, "omni-markdown", &e);
            }
        }
        if !made {
            // Without the omni binary still keep a redacted transcript so another machine can
            // continue indirectly from the shared store.
            let body = source_path
                .as_deref()
                .filter(|p| Path::new(p).is_file())
                .map(local_transcript_body)
                .filter(|b| !b.trim().is_empty());
            if let Some(body) = body {
                match write_atomic(&transcript_abs, body.as_bytes()) {
                    Ok(()) => made = true,
                    Err(e) => record_error(a, "transcript-write", &e),
                }
            }
        }
        if made {
            record.insert("transcript".into(), json!(transcript_rel));
            if let Some(tokens) = transcript_tokens(&transcript_abs) {
                record.insert("context_tokens".into(), json!(tokens));
            }
        }
    }
}

fn run_push(a: &Args) {
    if !matches!(a.mode.as_str(), "push") {
        return;
    }
    let env: BTreeMap<String, String> = std::env::vars().collect();
    cleanup_temps(a);
    let Some(issue) = issue_of(&a.task_root, &a.workdir) else {
        record_error(a, "push", "no issue context in task root/workdir");
        return;
    };
    if !ID_RE.is_match(&a.workspace) || !ID_RE.is_match(&a.agent) || !ID_RE.is_match(&a.task) {
        record_error(a, "push", "invalid workspace/agent/task id");
        return;
    }
    let path = record_path(a, &issue);
    let now = clock::now();
    let existing = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned());
    let had_start_record = existing.is_some();
    let mut record = existing.unwrap_or_else(|| base_record(a, &env, now));
    if !had_start_record {
        // Without a start record we do not know when this task began; do not filter sessions by
        // the push timestamp (which would exclude the session written during the task).
        record.remove("started_epoch");
    }
    record.insert("exited_at".into(), json!(clock::utc_z(now)));
    record.insert("exit_code".into(), json!(a.exit_code.unwrap_or(0)));
    record.insert("exited_epoch".into(), json!(now));
    // The session may still be here; export it before the next task can overwrite state.
    export_artifacts(a, &env, &issue, &mut record);
    let repos = snapshot_repos(a, &issue);
    if !repos.is_empty() {
        record.insert("repos".into(), Value::Array(repos));
    }
    if let Err(e) = write_json(&path, &Value::Object(record)) {
        record_error(a, "record-write", &e);
    }
    prune(a, &issue, &env);
}

// --- task start (decide direct vs indirect) ----------------------------------------------------

fn effective_threshold(env: &BTreeMap<String, String>) -> u64 {
    let configured = env_u64(env, "HANDOFF_DIRECT_MAX_TOKENS", 0);
    if configured > 0 {
        configured
    } else {
        env_u64(
            env,
            "FLEET_HANDOFF_DIRECT_MAX_TOKENS",
            DIRECT_DEFAULT_TOKENS,
        )
    }
}

fn append_pointer(a: &Args, handoff_md: &Path) {
    let pointer = format!(
        "\n\n{MARKER}\n## Handoff from a previous agent\n\nAnother agent ({}, {}) worked on this issue before you. Read `{}` before starting.\n",
        a.agent_name,
        a.cli,
        handoff_md.to_string_lossy()
    );
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let path = Path::new(&a.workdir).join(name);
        if !path.is_file() {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && !text.contains(MARKER)
            && let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&path)
        {
            let _ = f.write_all(pointer.as_bytes());
        }
    }
}

fn digest(
    messages: &[(String, String)],
    files: &[String],
    transcript: &str,
    max_chars: usize,
) -> String {
    if messages.is_empty() {
        let transcript = strip_tool_activity(transcript);
        if transcript.trim().is_empty() {
            return String::new();
        }
        let chars: Vec<char> = transcript.chars().collect();
        if chars.len() <= max_chars {
            return transcript.to_string();
        }
        let head = max_chars / 3;
        let tail = max_chars - head;
        let mut out: String = chars[..head].iter().collect();
        out.push_str("\n\n… middle omitted — read transcript.md for details …\n\n");
        out.extend(chars[chars.len() - tail..].iter());
        return out;
    }
    let mut body = String::new();
    if !files.is_empty() {
        body.push_str("## Files edited or written\n");
        for f in files {
            body.push_str(&format!("- {}\n", redact(f)));
        }
        body.push('\n');
    }
    let start = messages.len().saturating_sub(MAX_MESSAGES);
    for (role, text) in &messages[start..] {
        let mut text = redact(text);
        if text.chars().count() > MAX_CHARS {
            text = format!("{} …", text.chars().take(MAX_CHARS).collect::<String>());
        }
        if role == "tool" {
            body.push_str(&format!("- _{text}_\n"));
        } else {
            body.push_str(&format!("**{role}:**\n\n{text}\n\n"));
        }
    }
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= max_chars {
        return body;
    }
    let head = max_chars / 3;
    let tail = max_chars - head;
    let mut out: String = chars[..head].iter().collect();
    out.push_str("\n… middle omitted — read transcript.md for details …\n");
    out.extend(chars[chars.len() - tail..].iter());
    out
}

fn write_indirect(
    a: &Args,
    pred: &Map<String, Value>,
    env: &BTreeMap<String, String>,
    out_dir: &Path,
) {
    let _ = make_dirs(out_dir);
    let prev_workdir = opt_string(&Some(pred.clone()), "workdir");
    let prev_machine = opt_string(&Some(pred.clone()), "machine");
    let prev_workdir_ok = !prev_workdir.is_empty() && Path::new(&prev_workdir).is_dir();
    let same_machine = prev_machine == a.machine;
    let same_dir =
        prev_workdir_ok && realpath(Path::new(&prev_workdir)) == realpath(Path::new(&a.workdir));

    // Predecessor transcript from shared store, or local session fallback.
    let prev_transcript = pred
        .get("transcript")
        .and_then(Value::as_str)
        .map(|rel| Path::new(&a.dir).join(rel))
        .filter(|p| p.is_file());
    let transcript_from_shared = prev_transcript.is_some();
    let mut transcript_text = prev_transcript
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let recorded_local = pred
        .get("session_path")
        .and_then(Value::as_str)
        .filter(|p| Path::new(p).is_file())
        .map(String::from);
    let mut local_session: Option<String> = None;
    if !transcript_from_shared {
        local_session = if same_machine { recorded_local } else { None };
        if transcript_text.is_empty()
            && let Some(session_path) = local_session.as_deref()
        {
            if let Ok(parsed) = parse_session(session_path) {
                let mut t = String::new();
                for (role, text) in parsed.0 {
                    if role == "tool" {
                        t.push_str(&format!(
                            "- _{}_{}
",
                            redact(&text),
                            ""
                        ));
                    } else {
                        t.push_str(&format!(
                            "**{}:**

{}

",
                            role,
                            redact(&text)
                        ));
                    }
                }
                transcript_text = t;
            } else if let Ok(raw) = std::fs::read_to_string(session_path) {
                transcript_text = redact(&raw);
            }
        }
    }
    let (messages, files): (Vec<(String, String)>, Vec<String>) = if transcript_from_shared {
        // The shared transcript is authoritative; never let an unrelated local session override it.
        (Vec::new(), Vec::new())
    } else {
        local_session
            .as_deref()
            .and_then(|s| parse_session(s).ok())
            .unwrap_or_default()
    };
    let transcript_path = out_dir.join("transcript.md");
    if let Err(e) = std::fs::write(&transcript_path, transcript_text.as_bytes()) {
        record_error(a, "handoff-transcript-write", &e.to_string());
    }
    let _ = std::fs::set_permissions(&transcript_path, std::fs::Permissions::from_mode(0o600));

    // Repo snapshot for cross-machine continuation.
    let mut repo_notes = Vec::new();
    if !same_machine || !prev_workdir_ok {
        repo_notes = materialize_repos(a, pred, out_dir);
    }

    let mut md: Vec<String> = vec![
        "# Handoff from the previous agent on this issue".into(),
        String::new(),
        format!(
            "Generated by the machine when this task started ({} UTC).",
            clock::utc_minute(clock::now())
        ),
        format!(
            "The previous run of this issue was agent **{}** (`{}`, CLI `{}`, task `{}`, machine `{}`, started {}). Its conversation is not resumed in this session; the essentials are below and the full redacted transcript is at `{}`. Issue comments remain the authoritative history.",
            val_string(&Some(pred.clone()), "agent_name"),
            val_string(&Some(pred.clone()), "agent_id"),
            val_string(&Some(pred.clone()), "cli"),
            val_string(&Some(pred.clone()), "task_id"),
            val_string(&Some(pred.clone()), "machine"),
            val_string(&Some(pred.clone()), "started_at"),
            transcript_path.to_string_lossy(),
        ),
        String::new(),
        "## Workdir".into(),
        String::new(),
    ];
    if same_dir {
        md.push(format!("Same workdir as now: `{prev_workdir}`."));
    } else if same_machine && prev_workdir_ok {
        md.push(format!(
            "Mounted **read-only** at `{prev_workdir}`: copy or cherry-pick what you need from it."
        ));
    } else if prev_workdir_ok {
        md.push(format!(
            "The previous workdir `{prev_workdir}` is on machine `{prev_machine}`; a snapshot of its repositories is below `{}`.",
            out_dir.join("predecessor").to_string_lossy()
        ));
    } else {
        md.push(format!(
            "`{prev_workdir}` is not on this machine (previous machine `{prev_machine}`; snapshot may be under `handoff/predecessor`)."
        ));
    }
    if !repo_notes.is_empty() {
        md.push(String::new());
        for n in &repo_notes {
            md.push(format!("- {n}"));
        }
    }
    let repos = if same_machine && prev_workdir_ok {
        git_lines(&prev_workdir)
    } else {
        pred.get("repos")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| r.as_object())
                    .map(|r| {
                        format!(
                            "- `{}` (`{}` on {}): branch `{}`, head `{}`, {} uncommitted change(s)",
                            r.get("name").and_then(Value::as_str).unwrap_or("repo"),
                            r.get("path").and_then(Value::as_str).unwrap_or(""),
                            prev_machine,
                            r.get("branch").and_then(Value::as_str).unwrap_or("?"),
                            r.get("head").and_then(Value::as_str).unwrap_or("?"),
                            r.get("dirty").and_then(Value::as_u64).unwrap_or(0),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    if !repos.is_empty() {
        md.push(String::new());
        md.push("Repositories:".into());
        md.push(String::new());
        md.extend(repos);
    }
    if !files.is_empty() {
        md.push(String::new());
        md.push("## Files it edited".into());
        md.push(String::new());
        let start = files.len().saturating_sub(50);
        for f in &files[start..] {
            md.push(format!("- `{f}`"));
        }
    }
    md.push(String::new());
    md.push("## Conversation (digest; secrets redacted)".into());
    md.push(String::new());
    let body = digest(&messages, &files, &transcript_text, DIGEST_CHARS);
    if body.is_empty() {
        md.push(format!(
            "No session transcript found for CLI `{}`.",
            val_string(&Some(pred.clone()), "cli")
        ));
    } else {
        md.push(body);
    }
    let handoff_md = out_dir.join("HANDOFF.md");
    if let Err(e) = std::fs::write(&handoff_md, format!("{}\n", md.join("\n").trim_end())) {
        record_error(a, "handoff-md-write", &e.to_string());
    }
    append_pointer(a, &handoff_md);
    let _ = env;

    // Directives consumed by agent-sandbox.
    if same_machine && prev_workdir_ok && !same_dir {
        println!("ro {prev_workdir}");
    }
    // Indirect handoff always starts fresh: strip any stale resume/session argument from the
    // daemon, including the same-agent/same-CLI missing-session fallback.
    println!("fresh {}", a.cli);
    let mut old_files: Vec<String> = Vec::new();
    if let Some(p) = pred.get("session_path").and_then(Value::as_str)
        && !p.is_empty()
    {
        old_files.push(p.to_string());
    }
    if let Some(arr) = pred.get("session_files").and_then(Value::as_array) {
        for s in arr.iter().filter_map(Value::as_str) {
            if !s.is_empty() && !old_files.iter().any(|x| x == s) {
                old_files.push(s.to_string());
            }
        }
    }
    for p in old_files {
        println!("old-session {p}");
    }
    if let Some(arr) = pred.get("session_dirs").and_then(Value::as_array) {
        for d in arr.iter().filter_map(Value::as_str) {
            if !d.is_empty() && !a.session_dirs.iter().any(|x| x == d) {
                println!("old-session-dir {d}");
            }
        }
    }
    if a.cli == "codex" {
        println!("reject-resume {}", a.cli);
    }
}

fn write_direct_note(
    a: &Args,
    pred: &Map<String, Value>,
    out_dir: &Path,
    prev_workdir: &str,
    prev_workdir_ok: bool,
    same_dir: bool,
    repo_notes: &[String],
) {
    let _ = make_dirs(out_dir);
    let prev_machine = opt_string(&Some(pred.clone()), "machine");
    let same_machine = prev_machine == a.machine;
    let mut md: Vec<String> = vec![
        "# Direct session handoff".into(),
        String::new(),
        format!(
            "This task started from the native session of the previous run ({}, {}, CLI `{}`, machine `{}`, task `{}`). The conversation itself was imported, but its workdir and files are not automatically in this task's directory.",
            val_string(&Some(pred.clone()), "agent_name"),
            val_string(&Some(pred.clone()), "agent_id"),
            val_string(&Some(pred.clone()), "cli"),
            prev_machine,
            val_string(&Some(pred.clone()), "task_id"),
        ),
        String::new(),
        "## Workdir".into(),
        String::new(),
    ];
    if same_dir {
        md.push(format!("Same workdir as now: `{prev_workdir}`."));
    } else if same_machine && prev_workdir_ok {
        md.push(format!(
            "Previous workdir is mounted **read-only** at `{prev_workdir}`."
        ));
    } else if prev_workdir_ok {
        md.push(format!(
            "Previous workdir `{prev_workdir}` was on machine `{prev_machine}`; a copy of its repositories is under `{}`.",
            out_dir.join("predecessor").to_string_lossy()
        ));
    } else {
        md.push(format!(
            "Previous workdir `{prev_workdir}` (machine `{prev_machine}`) no longer exists; see the repository snapshot below `{}`.",
            out_dir.join("predecessor").to_string_lossy()
        ));
    }
    if !repo_notes.is_empty() {
        md.push(String::new());
        for n in repo_notes {
            md.push(format!("- {n}"));
        }
    }
    let handoff_md = out_dir.join("HANDOFF.md");
    if let Err(e) = std::fs::write(&handoff_md, format!("{}\n", md.join("\n").trim_end())) {
        record_error(a, "direct-note-write", &e.to_string());
    }
    append_pointer(a, &handoff_md);
}

fn run_start(a: &Args) {
    if !matches!(
        a.mode.as_str(),
        "summary" | "transcript" | "auto" | "indirect"
    ) || !ID_RE.is_match(&a.workspace)
        || !ID_RE.is_match(&a.agent)
        || !ID_RE.is_match(&a.task)
    {
        return;
    }
    cleanup_temps(a);
    let Some(issue) = issue_of(&a.task_root, &a.workdir) else {
        return;
    };
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let records = load_records(a, &issue);
    let pred = records
        .iter()
        .find(|(_, r)| r.get("task_id").and_then(Value::as_str) != Some(a.task.as_str()))
        .map(|(_, r)| r.clone());
    let now = clock::now();
    let mut record = base_record(a, &env, now);
    record.insert("started_epoch".into(), json!(now));
    if let Err(e) = write_json(&record_path(a, &issue), &Value::Object(record)) {
        record_error(a, "record-start-write", &e);
    }
    let Some(pred) = pred else {
        return;
    };
    let same_machine = opt_string(&Some(pred.clone()), "machine") == a.machine;
    let same_agent = pred.get("agent_id").and_then(Value::as_str) == Some(a.agent.as_str());
    let same_cli = pred.get("cli").and_then(Value::as_str) == Some(a.cli.as_str());
    if same_machine && same_agent && same_cli {
        // Keep the native resume / cold-resume path only if the predecessor session still exists.
        let exists = match pred.get("session_path").and_then(Value::as_str) {
            Some(path) => Path::new(path).is_file(),
            None => pred
                .get("session_ref")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()),
        };
        if exists {
            return;
        }
        record_error(
            a,
            "same-agent-session-missing",
            "native session is missing; using handoff instead",
        );
    }
    let out_dir = Path::new(&a.task_root).join("handoff");
    let prev_workdir = opt_string(&Some(pred.clone()), "workdir");
    let prev_workdir_ok = !prev_workdir.is_empty() && Path::new(&prev_workdir).is_dir();
    let same_dir =
        prev_workdir_ok && realpath(Path::new(&prev_workdir)) == realpath(Path::new(&a.workdir));

    if a.mode == "auto" {
        let bundle_rel = pred.get("bundle").and_then(Value::as_str);
        let tokens = pred
            .get("context_tokens")
            .and_then(Value::as_u64)
            .or_else(|| {
                pred.get("transcript")
                    .and_then(Value::as_str)
                    .and_then(|rel| transcript_tokens(&Path::new(&a.dir).join(rel)))
            });
        let threshold = effective_threshold(&env);
        if let (Some(bundle_rel), Some(tokens)) = (bundle_rel, tokens)
            && tokens <= threshold
            && !a.home.is_empty()
        {
            let bundle = Path::new(&a.dir).join(bundle_rel);
            let imported =
                match omni::import_bundle(&bundle, &BTreeMap::new(), Path::new(&a.workdir)) {
                    Ok(v) => v,
                    Err(e) => {
                        record_error(a, "omni-import", &e);
                        write_indirect(a, &pred, &env, &out_dir);
                        return;
                    }
                };
            match omni::materialize(&imported, &a.cli, Path::new(&a.home), Path::new(&a.workdir)) {
                Err(e) => record_error(a, "omni-materialize", &e),
                Ok(created) => {
                    let value = if matches!(a.cli.as_str(), "pi" | "omp") {
                        created
                    } else {
                        created
                            .split_once(':')
                            .map(|(_, id)| id.to_string())
                            .unwrap_or(created)
                    };
                    let mut repo_notes = Vec::new();
                    if !same_machine || !prev_workdir_ok {
                        repo_notes = materialize_repos(a, &pred, &out_dir);
                    }
                    write_direct_note(
                        a,
                        &pred,
                        &out_dir,
                        &prev_workdir,
                        prev_workdir_ok,
                        same_dir,
                        &repo_notes,
                    );
                    if same_machine && prev_workdir_ok && !same_dir {
                        println!("ro {prev_workdir}");
                    }
                    println!("resume {} {value}", a.cli);
                    return;
                }
            }
        }
    }
    write_indirect(a, &pred, &env, &out_dir);
}

pub fn main_handoff(args: Vec<String>) {
    let a = parse_args(&args);
    if a.mode == "push" {
        run_push(&a);
    } else {
        run_start(&a);
    }
}

// --- Codex stdio proxy ------------------------------------------------------------------------

fn rewrite_rpc(cli: &str, resume: &str, line: &str) -> Option<String> {
    let Ok(mut v) = serde_json::from_str::<Value>(line) else {
        return None;
    };
    let method = v.get("method").and_then(Value::as_str).unwrap_or("");
    let (from, to, key) = match cli {
        "codex" => ("thread/start", "thread/resume", "threadId"),
        _ => return None,
    };
    if method != from && method != to {
        return None;
    }
    if resume.is_empty() {
        return None;
    }
    v["method"] = json!(to);
    if !v.get("params").is_some_and(Value::is_object) {
        v["params"] = json!({});
    }
    if let Some(params) = v["params"].as_object_mut() {
        params.insert(key.into(), json!(resume));
    }
    Some(v.to_string())
}

/// JSON-RPC error for a stale resume in indirect mode: Codex treats a protocol error from
/// `thread/resume` as recoverable and falls back to `thread/start`. Field names follow the
/// installed Multica daemon: `thread/resume` params.threadId.
fn reject_rpc(cli: &str, line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    let method = v.get("method").and_then(Value::as_str).unwrap_or("");
    let target = match cli {
        "codex" => "thread/resume",
        _ => return None,
    };
    if method != target {
        return None;
    }
    let id = v.get("id").cloned().unwrap_or(Value::Null);
    let code = -32000;
    Some(
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": "no session found on this machine"},
        })
        .to_string(),
    )
}

/// `fleet-agent cli-proxy --cli <cli> [--resume <id> | --reject-resume] -- <real-cli> [args...]`.
/// Direct mode rewrites the initial Codex resume request to the materialised session;
/// indirect mode answers a stale resume/load with a JSON-RPC error so the daemon starts fresh.
pub fn main_proxy(args: Vec<String>) -> ! {
    let mut cli = String::new();
    let mut resume = String::new();
    let mut reject_resume = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--cli" if i + 1 < args.len() => {
                cli = args[i + 1].clone();
                i += 2;
            }
            "--resume" if i + 1 < args.len() => {
                resume = args[i + 1].clone();
                i += 2;
            }
            "--reject-resume" => {
                reject_resume = true;
                i += 1;
            }
            "--" => {
                i += 1;
                break;
            }
            _ => i += 1,
        }
    }
    let Some(program) = args.get(i).cloned() else {
        eprintln!("fleet-agent cli-proxy: missing -- <program>");
        std::process::exit(2);
    };
    let child_args = args[i + 1..].to_vec();
    let Ok(mut child) = Command::new(&program)
        .args(&child_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    else {
        std::process::exit(1);
    };
    let mut child_in = child.stdin.take().expect("stdin");
    let child_out = child.stdout.take().expect("stdout");
    let out_thread = std::thread::spawn(move || {
        let reader = BufReader::new(child_out);
        let mut out = std::io::stdout();
        for line in reader.lines().map_while(Result::ok) {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    });
    let stdin = std::io::stdin();
    let mut rewrote = false;
    for line in stdin.lock().lines().map_while(Result::ok) {
        let out_line = if reject_resume {
            reject_rpc(&cli, &line).unwrap_or(line)
        } else if !rewrote {
            match rewrite_rpc(&cli, &resume, &line) {
                Some(rewritten) => {
                    rewrote = true;
                    rewritten
                }
                None => line,
            }
        } else {
            line
        };
        if writeln!(child_in, "{out_line}").is_err() {
            break;
        }
        let _ = child_in.flush();
    }
    drop(child_in);
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    let _ = out_thread.join();
    std::process::exit(code);
}

pub fn main_history(args: Vec<String>) -> ! {
    match omni::history(&args) {
        Ok(out) => {
            print!("{out}");
            if !out.ends_with('\n') {
                println!();
            }
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("fleet-history: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets() {
        let text = "GH_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123 and Authorization: Bearer abcdefghijklmnopqrstuvwxyz";
        let out = redact(text);
        assert!(!out.contains("ghp_abcdefghijklmnopqrstuvwxyz0123"), "{out}");
        assert!(out.contains("GH_TOKEN=[redacted]"), "{out}");
        assert!(!out.contains("abcdefghijklmnopqrstuvwxyz"));
    }

    #[test]
    fn parses_pi_session_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let content = [
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"agent1 was here GH_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123"},{"type":"tool_use","name":"Edit","input":{"file_path":"/repo/a.py"}}]}}"#,
            r#"{"type":"message","message":{"role":"user","content":"next"}}"#,
        ]
        .join("\n");
        std::fs::write(&path, content).unwrap();
        let (messages, files) = parse_session(path.to_str().unwrap()).unwrap();
        assert_eq!(files, ["/repo/a.py"]);
        assert!(
            messages
                .iter()
                .any(|(r, t)| r == "assistant" && t.contains("agent1 was here"))
        );
        let md = redact(&messages[0].1);
        assert!(!md.contains("ghp_"));
    }

    #[test]
    fn claude_slugs_and_ids() {
        assert_eq!(slug("/data/ws/a_b"), "-data-ws-a-b");
        assert!(ID_RE.is_match("issue1"));
        assert!(!ID_RE.is_match("bad/issue"));
    }

    #[test]
    fn shared_ledger_is_per_task_and_cross_machine() {
        let t = tempfile::tempdir().unwrap();
        let ws = t.path().join("ws1/task1/workdir");
        std::fs::create_dir_all(ws.join(".multica")).unwrap();
        std::fs::write(
            ws.join(".multica/daemon_task_context.json"),
            r#"{"issue_id":"issue1"}"#,
        )
        .unwrap();
        let root = t.path().join("ws1/task1");
        let dir = t.path().join("handoff");
        let mut a = Args {
            mode: "summary".into(),
            dir: dir.to_string_lossy().into(),
            workspace: "ws1".into(),
            agent: "agent1".into(),
            agent_name: "agent1".into(),
            cli: "claude".into(),
            task: "task1".into(),
            task_root: root.to_string_lossy().into(),
            workdir: ws.to_string_lossy().into(),
            home: "/nonexistent".into(),
            machine: "machine-a".into(),
            ..Default::default()
        };
        run_start(&a);
        let rec = issue_dir(&a, "issue1").join("task1.json");
        assert!(rec.is_file(), "start record not written");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&rec).unwrap()).unwrap();
        assert_eq!(v["machine"], "machine-a");
        assert_eq!(v["cli"], "claude");

        // A second machine's task sees the predecessor record and writes a remote handoff.
        let ws2 = t.path().join("ws1/task2/workdir");
        std::fs::create_dir_all(ws2.join(".multica")).unwrap();
        std::fs::write(
            ws2.join(".multica/daemon_task_context.json"),
            r#"{"issue_id":"issue1"}"#,
        )
        .unwrap();
        let root2 = t.path().join("ws1/task2");
        a.mode = "indirect".into();
        a.task = "task2".into();
        a.task_root = root2.to_string_lossy().into();
        a.workdir = ws2.to_string_lossy().into();
        a.machine = "machine-b".into();
        run_start(&a);
        let md = root2.join("handoff/HANDOFF.md");
        assert!(md.is_file(), "remote predecessor must write HANDOFF.md");
        let text = std::fs::read_to_string(md).unwrap();
        assert!(text.contains("machine-a"), "{text}");
        assert!(text.contains("transcript.md"), "{text}");
        assert!(root2.join("handoff/transcript.md").is_file());
    }

    #[test]
    fn another_cli_harness_continues_the_issues_workspace() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("handoff");
        let ws = t.path().join("ws1/task1/workdir");
        std::fs::create_dir_all(ws.join(".multica")).unwrap();
        std::fs::write(
            ws.join(".multica/daemon_task_context.json"),
            r#"{"issue_id":"issue1"}"#,
        )
        .unwrap();
        let mut a = Args {
            mode: "summary".into(),
            dir: dir.to_string_lossy().into(),
            workspace: "ws1".into(),
            agent: "agent1".into(),
            agent_name: "Claude agent".into(),
            cli: "claude".into(),
            task: "task1".into(),
            task_root: t.path().join("ws1/task1").to_string_lossy().into(),
            workdir: ws.to_string_lossy().into(),
            home: "/nonexistent".into(),
            machine: "machine-a".into(),
            ..Default::default()
        };
        run_start(&a);
        // make the predecessor older even when both runs start in the same clock tick
        let rec = issue_dir(&a, "issue1").join("task1.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&rec).unwrap()).unwrap();
        v["started_epoch"] = json!(clock::now() - 100.0);
        std::fs::write(&rec, serde_json::to_vec_pretty(&v).unwrap()).unwrap();

        let ws2 = t.path().join("ws1/task2/workdir");
        std::fs::create_dir_all(ws2.join(".multica")).unwrap();
        std::fs::write(
            ws2.join(".multica/daemon_task_context.json"),
            r#"{"issue_id":"issue1"}"#,
        )
        .unwrap();
        a.mode = "indirect".into();
        a.agent = "agent2".into();
        a.agent_name = "Codex agent".into();
        a.cli = "codex".into();
        a.task = "task2".into();
        a.task_root = t.path().join("ws1/task2").to_string_lossy().into();
        a.workdir = ws2.to_string_lossy().into();
        run_start(&a);
        let md = t.path().join("ws1/task2/handoff/HANDOFF.md");
        let text = std::fs::read_to_string(&md).unwrap();
        assert!(
            text.contains("Claude agent") && text.contains("CLI `claude`"),
            "{text}"
        );
        assert!(text.contains("Mounted **read-only** at"), "{text}");
        let rec2 = issue_dir(&a, "issue1").join("task2.json");
        let v2: Value = serde_json::from_str(&std::fs::read_to_string(&rec2).unwrap()).unwrap();
        assert_eq!(v2["cli"], "codex");
        assert_eq!(v2["agent_id"], "agent2");
    }

    #[test]
    fn without_a_start_record_only_the_daemon_session_is_exported() {
        let t = tempfile::tempdir().unwrap();
        let mine = t.path().join("mine.jsonl");
        std::fs::write(
            &mine,
            r#"{"payload":{"role":"user","content":[{"type":"text","text":"my task"}]}}"#,
        )
        .unwrap();
        // the same agent's session store holds another task's session, written last
        let sessions = t.path().join("home/.codex/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("other.jsonl"),
            r#"{"payload":{"role":"user","content":[{"type":"text","text":"other task"}]}}"#,
        )
        .unwrap();
        let a = Args {
            mode: "push".into(),
            dir: t.path().join("handoff").to_string_lossy().into(),
            workspace: "ws1".into(),
            agent: "agent1".into(),
            cli: "codex".into(),
            task: "task1".into(),
            home: t.path().join("home").to_string_lossy().into(),
            sessions: vec![mine.to_string_lossy().into()],
            ..Default::default()
        };
        let mut record = Map::new();
        assert!(write_local_transcript(
            &a,
            &BTreeMap::new(),
            "issue1",
            None,
            &mut record
        ));
        let text =
            std::fs::read_to_string(Path::new(&a.dir).join(record["transcript"].as_str().unwrap()))
                .unwrap();
        assert!(text.contains("my task"), "{text}");
        assert!(!text.contains("other task"), "{text}");
    }

    #[test]
    fn reject_stale_resume_is_scoped_to_resume_method() {
        let stale =
            r#"{"jsonrpc":"2.0","id":7,"method":"thread/resume","params":{"threadId":"old"}}"#;
        let reply = reject_rpc("codex", stale).expect("reject");
        let v: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["error"]["code"], -32000);
        let fresh = r#"{"jsonrpc":"2.0","id":8,"method":"thread/start","params":{}}"#;
        assert!(reject_rpc("codex", fresh).is_none());
    }

    #[test]
    fn rewrite_rpc_targets_resume() {
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"thread/start","params":{}}"#;
        let out = rewrite_rpc("codex", "abc", line).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["method"], "thread/resume");
        assert_eq!(v["params"]["threadId"], "abc");
    }
    #[test]
    fn cleanup_removes_omni_and_own_stale_temps() {
        let t = tempfile::tempdir().unwrap();
        let omni_tmp = t.path().join(".tmpAbCdEf");
        let own_tmp = t.path().join(".issue.task.123.tmp");
        std::fs::write(&omni_tmp, "x").unwrap();
        std::fs::write(&own_tmp, "x").unwrap();
        for p in [&omni_tmp, &own_tmp] {
            let status = Command::new("touch")
                .args(["-d", "2 hours ago"])
                .arg(p)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let a = Args {
            dir: t.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        cleanup_temps(&a);
        assert!(!omni_tmp.exists());
        assert!(!own_tmp.exists());
    }

    #[test]
    fn parses_session_dir_separately() {
        let a = parse_args(&[
            "--mode=auto".into(),
            "--session=/tmp/s.jsonl".into(),
            "--session-dir".into(),
            "/tmp/dir".into(),
        ]);
        assert_eq!(a.sessions, ["/tmp/s.jsonl"]);
        assert_eq!(a.session_dirs, ["/tmp/dir"]);
    }

    #[test]
    fn strips_historical_tool_activity_from_digest() {
        let text = "## Session\nhello\n## Historical Tool Activity\n### Tool result\nsecret output\n## Boundaries\nend";
        let out = strip_tool_activity(text);
        assert!(out.contains("hello"));
        assert!(out.contains("## Boundaries"));
        assert!(!out.contains("secret output"));
    }

    #[test]
    fn snapshot_patch_includes_untracked_files() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).success());
        assert!(git(&["config", "user.email", "t@t"]).success());
        assert!(git(&["config", "user.name", "t"]).success());
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        assert!(git(&["add", "a.txt"]).success());
        assert!(git(&["commit", "-q", "-m", "init"]).success());
        std::fs::write(repo.join("untracked.txt"), "new file\n").unwrap();
        let patch = repo_patch(&repo);
        assert!(patch.contains("untracked.txt"), "{patch}");
        assert!(patch.contains("new file"), "{patch}");
    }
}
