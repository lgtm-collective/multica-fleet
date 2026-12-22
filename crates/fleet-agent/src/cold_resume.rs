//! `fleet-agent cold-resume [cli args...]`: the cold-resume guard (HOME-51, HOME-100).
//!
//! Rust port of the machine image's `multica-cold-resume`: declines an expensive resume whose
//! prompt cache is gone (idle too long or a different model), stores a hand-off for the task and
//! answers like the CLI does for a resume it refuses, so Multica retries with a fresh session that
//! gets the hand-off as an appended system prompt.
//!
//! | CLI | Resume | Refusal Multica retries fresh on | Hand-off |
//! |---|---|---|---|
//! | `claude` | `--resume <id>` (transcript in `projects/<slug(cwd)>/<id>.jsonl`) | `No conversation found with session ID: <id>` | `--append-system-prompt-file` |
//! | `pi` | `--session <file>` with messages (fresh runs get an empty file) | `Stored session working directory does not exist` + exit 1 | `--append-system-prompt <file>` |
//!
//! Codex and Oh My Pi pass through their guard unchanged.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::clock;
use crate::profiles::EnvMap;

const SHIM_DIR: &str = "/usr/local/lib/multica-agent-runtime/guard-bin";
const DIGEST_CHARS: usize = 80_000;
const HANDOFF_MAX_AGE: f64 = 24.0 * 3600.0;
const FAMILIES: [&str; 5] = ["opus", "sonnet", "haiku", "fable", "mythos"];
const FILE_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,128}$").unwrap());
static SID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,128}$").unwrap());
static SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^]]*\]$").unwrap());
static DATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-\d{8}$").unwrap());
static NON_ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9]").unwrap());

fn env_int(env: &EnvMap, name: &str, default: i64) -> i64 {
    env.get(name)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(default)
}

fn state_dir(env: &EnvMap) -> PathBuf {
    if let Some(dir) = env.get("COLD_RESUME_STATE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    let base = env
        .get("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| {
            let home = env.get("HOME").cloned().unwrap_or_else(|| "/".into());
            format!("{home}/.local/state")
        });
    PathBuf::from(base).join("multica-cold-resume")
}

/// Per-agent home used by `agent-sandbox`: `/data/agent-homes/<MULTICA_AGENT_ID>` unless
/// `AGENT_SANDBOX_HOMES` overrides it.
fn agent_home(env: &EnvMap) -> Option<PathBuf> {
    let id = task_env_value(env, "MULTICA_AGENT_ID");
    if !ID_RE.is_match(&id) {
        return None;
    }
    let homes = env
        .get("AGENT_SANDBOX_HOMES")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "/data/agent-homes".into());
    Some(PathBuf::from(homes).join(id))
}

/// Claude sessions live in the per-agent home (`/data/agent-homes/<id>/.claude`), while the
/// guard wrapper runs before `agent-sandbox` with the runner's `CLAUDE_CONFIG_DIR=/home/agent/.claude`.
/// Resolve the same directory the sandbox will bind, falling back to the env for probes/tests.
fn claude_dir(env: &EnvMap) -> PathBuf {
    let home = env.get("HOME").cloned().unwrap_or_else(|| "/".into());
    let default_dir = PathBuf::from(&home).join(".claude");
    let explicit = env
        .get("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    // A custom CLAUDE_CONFIG_DIR (not the runner's default) is honored by agent-sandbox too;
    // only the default path is mapped to the per-agent home inside the sandbox.
    if let Some(dir) = explicit.as_ref()
        && dir != &PathBuf::from("/home/agent/.claude")
        && dir != &default_dir
    {
        return dir.clone();
    }
    if let Some(agent_home) = agent_home(env) {
        return agent_home.join(".claude");
    }
    explicit.unwrap_or(default_dir)
}

fn log(msg: &str) {
    eprintln!("multica-cold-resume: {msg}");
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
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// JSON with Python's default separators (`", "`, `": "`): the event log format the tests/UI read.
fn json_python(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => {
            if *b {
                "true".into()
            } else {
                "false".into()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}")),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(json_python).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap_or_else(|_| format!("{k:?}")),
                    json_python(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn record(env: &EnvMap, event: Map<String, Value>) {
    let dir = state_dir(env);
    let run = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let mut full = Map::new();
        full.insert("time".into(), json!(clock::iso_utc(clock::now())));
        for (k, v) in event {
            full.insert(k, v);
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("events.jsonl"))?;
        f.write_all(json_python(&Value::Object(full)).as_bytes())?;
        f.write_all(b"\n")
    };
    let _ = run();
}

fn next_command(env: &EnvMap, cli: &str) -> Result<String, String> {
    if let Some(cmd) = env.get("COLD_RESUME_NEXT").filter(|s| !s.is_empty()) {
        return Ok(cmd.clone());
    }
    let path = env.get("PATH").cloned().unwrap_or_default();
    let shim = realpath(Path::new(SHIM_DIR));
    for d in path.split(':') {
        if d.is_empty() {
            continue;
        }
        if realpath(Path::new(d)) == shim {
            continue;
        }
        let p = Path::new(d).join(cli);
        if let Ok(meta) = std::fs::metadata(&p)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Ok(p.to_string_lossy().into_owned());
        }
    }
    Err(format!("multica-cold-resume: {cli} not found on PATH"))
}

fn realpath(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Value from the environment or the active warm-pool task env overlay file.
fn task_env_value(env: &EnvMap, key: &str) -> String {
    let mut value = env.get(key).cloned().unwrap_or_default();
    let path = env
        .get("MULTICA_TASK_ENV_FILE")
        .cloned()
        .unwrap_or_default();
    if value.is_empty()
        && !path.is_empty()
        && let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(data) = serde_json::from_str::<Value>(&text)
        && let Some(obj) = data.as_object()
        && obj.get("active").is_some_and(is_truthy)
        && let Some(v) = obj
            .get("env")
            .and_then(Value::as_object)
            .and_then(|e| e.get(key))
    {
        value = match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => py_str(other),
        };
    }
    value
}

fn task_id(env: &EnvMap) -> String {
    let tid = task_env_value(env, "MULTICA_TASK_ID");
    if ID_RE.is_match(&tid) {
        tid
    } else {
        String::new()
    }
}

fn arg_value(args: &[String], names: &[&str]) -> Option<String> {
    for (i, a) in args.iter().enumerate() {
        if names.iter().any(|n| a == n) && i + 1 < args.len() && !args[i + 1].starts_with('-') {
            return Some(args[i + 1].clone());
        }
        for n in names {
            if n.starts_with("--")
                && let Some(rest) = a.strip_prefix(&format!("{n}="))
            {
                return Some(rest.to_string());
            }
        }
    }
    None
}

// --- cache lifetime and model -----------------------------------------------------------------

fn claude_setting(env: &EnvMap, key: &str) -> Option<Value> {
    let files = [
        claude_dir(env).join("settings.json"),
        PathBuf::from("/etc/claude-code/managed-settings.json"),
    ];
    for f in files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match obj.get(key) {
            Some(v) if !v.is_null() => return Some(v.clone()),
            _ => continue,
        }
    }
    None
}

fn cache_lifetime(env: &EnvMap) -> i64 {
    let fixed = env_int(env, "COLD_RESUME_IDLE_MINUTES", 0);
    if fixed > 0 {
        return fixed * 60;
    }
    let ttl_value = env
        .get("CLAUDE_CODE_PROMPT_CACHE_TTL")
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.clone()))
        .or_else(|| claude_setting(env, "promptCacheTtl"));
    let ttl = if ttl_value.as_ref().and_then(Value::as_str) == Some("5m") {
        "5m"
    } else if ttl_value.as_ref().and_then(Value::as_str) == Some("1h") {
        "1h"
    } else {
        let short = env.get("FORCE_PROMPT_CACHING_5M").is_some_and(|v| v == "1")
            || [
                "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
            ]
            .iter()
            .any(|k| env.get(*k).is_some_and(|v| !v.is_empty()));
        if short { "5m" } else { "1h" }
    };
    if ttl == "5m" { 300 - 60 } else { 3600 - 120 }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModelKey {
    Family(String),
    Exact(String),
}

fn normalize(model: Option<&str>, env: &EnvMap) -> Option<ModelKey> {
    let model = model?;
    if model.is_empty() {
        return None;
    }
    let mut m = model.trim().to_lowercase();
    m = SUFFIX_RE.replace(&m, "").into_owned();
    m = DATE_RE.replace(&m, "").into_owned();
    if FAMILIES.contains(&m.as_str()) {
        let key = format!("ANTHROPIC_DEFAULT_{}_MODEL", m.to_uppercase());
        let pinned = env.get(&key).filter(|s| !s.is_empty());
        if let Some(pinned) = pinned
            && !FAMILIES.contains(&pinned.to_lowercase().as_str())
        {
            return normalize(Some(pinned), env);
        }
        return Some(ModelKey::Family(m));
    }
    Some(ModelKey::Exact(m))
}

fn model_switched(requested: Option<&ModelKey>, last: Option<&str>, env: &EnvMap) -> bool {
    let Some(requested) = requested else {
        return false;
    };
    let Some(last) = last else {
        return false;
    };
    let last_norm = normalize(Some(last), env);
    match requested {
        ModelKey::Family(family) => match last_norm {
            Some(ModelKey::Family(f)) => f != *family,
            Some(ModelKey::Exact(s)) => !s.contains(&format!("-{family}-")),
            None => true,
        },
        ModelKey::Exact(s) => last_norm != Some(ModelKey::Exact(s.clone())),
    }
}

// --- transcript ------------------------------------------------------------------------------

fn load(path: &Path) -> Result<Vec<Value>, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    f.read_to_end(&mut data).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for raw in data.split(|b| *b == b'\n') {
        if raw.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        if let Some(obj) = v.as_object()
            && !obj.get("isSidechain").is_some_and(is_truthy)
        {
            out.push(v);
        }
    }
    Ok(out)
}

fn file_time_size(path: &Path) -> Result<(f64, i64), String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    Ok((mtime, meta.len() as i64))
}

fn as_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn last_turn(entries: &[Value], path: &Path) -> Result<(Option<String>, f64, i64), String> {
    let (mtime, size) = file_time_size(path)?;
    for e in entries.iter().rev() {
        let obj = e.as_object();
        let msg = obj
            .and_then(|o| o.get("message"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let model_value = msg
            .get("model")
            .filter(|v| is_truthy(v))
            .or_else(|| {
                obj.and_then(|o| o.get("requestedModel"))
                    .filter(|v| is_truthy(v))
            })
            .cloned();
        let usage = msg
            .get("usage")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if obj.and_then(|o| o.get("type")).and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let model_str = model_value.as_ref().and_then(Value::as_str);
        if model_str == Some("<synthetic>") {
            continue;
        }
        if model_value.is_none() && usage.is_empty() {
            continue;
        }
        let mut tokens = 0i64;
        for k in [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "output_tokens",
        ] {
            tokens += as_int(usage.get(k));
        }
        let ts = obj
            .and_then(|o| o.get("timestamp"))
            .and_then(Value::as_str)
            .map(|s| s.replace('Z', "+00:00"))
            .and_then(|s| clock::parse_rfc3339(&s))
            .unwrap_or(mtime);
        let model = model_value.map(|v| py_str(&v));
        let tokens = if tokens != 0 { tokens } else { size / 4 };
        return Ok((model, ts, tokens));
    }
    Ok((None, mtime, size / 4))
}

fn clen(s: &str) -> usize {
    s.chars().count()
}

fn clip(text: &str, limit: usize) -> String {
    let text = text.trim();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let head = limit * 2 / 3;
    let tail = limit - head;
    let omitted = chars.len() - limit;
    format!(
        "{}\n[... {omitted} characters cut ...]\n{}",
        chars[..head].iter().collect::<String>(),
        chars[chars.len() - tail..].iter().collect::<String>()
    )
}

fn messages(entries: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut items = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for e in entries {
        let Some(obj) = e.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "user" && kind != "assistant" {
            continue;
        }
        let Some(msg) = obj.get("message").and_then(Value::as_object) else {
            continue;
        };
        if obj.get("isMeta").is_some_and(is_truthy) {
            continue;
        }
        let content = msg.get("content");
        let blocks: Vec<Value> = match content {
            Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        let mut parts: Vec<String> = Vec::new();
        for b in &blocks {
            let Some(b) = b.as_object() else {
                continue;
            };
            if b.get("type").and_then(Value::as_str) == Some("text") {
                let text = b.get("text").map(py_str).unwrap_or_default();
                let text = text.trim();
                if !text.is_empty() {
                    parts.push(clip(text, if kind == "user" { 6000 } else { 4000 }));
                }
            } else if b.get("type").and_then(Value::as_str) == Some("tool_use")
                && kind == "assistant"
            {
                let inp = b.get("input").and_then(Value::as_object);
                let name = b.get("name").map(py_str).unwrap_or_else(|| "None".into());
                parts.push(tool_line(&name, inp));
                let fp = inp.and_then(|i| {
                    i.get("file_path")
                        .filter(|v| is_truthy(v))
                        .or_else(|| i.get("notebook_path").filter(|v| is_truthy(v)))
                });
                if FILE_TOOLS.contains(&name.as_str())
                    && let Some(fp) = fp
                {
                    let fp = py_str(fp);
                    if !fp.is_empty() && !files.contains(&fp) {
                        files.push(fp);
                    }
                }
            }
        }
        if !parts.is_empty() {
            let label = if obj.get("isCompactSummary").is_some_and(is_truthy) {
                "Summary of the conversation before a compaction"
            } else if kind == "user" {
                "User"
            } else {
                "Agent"
            };
            items.push(format!("## {label}\n{}", parts.join("\n")));
        }
    }
    (items, files)
}

/// `[tool <name>: <what>]` for a tool call, `what` being its first path/command/pattern-like input.
fn tool_line(name: &str, inp: Option<&Map<String, Value>>) -> String {
    let keys = [
        "file_path",
        "notebook_path",
        "path",
        "command",
        "pattern",
        "url",
        "description",
    ];
    let what = inp
        .and_then(|i| {
            keys.iter()
                .filter_map(|k| i.get(*k))
                .find(|v| is_truthy(v))
                .map(py_str)
        })
        .unwrap_or_default();
    let detail = if !what.is_empty() {
        format!(": {}", clip(&what.replace('\n', " "), 200))
    } else {
        String::new()
    };
    format!("[tool {name}{detail}]")
}

fn digest(items: &[String], files: &[String], budget: usize) -> String {
    let first: Vec<&String> = items.iter().take(1).collect();
    let rest: &[String] = if items.len() > 1 { &items[1..] } else { &[] };
    let tail: Vec<String> = if files.is_empty() {
        Vec::new()
    } else {
        let start = files.len().saturating_sub(200);
        vec![format!(
            "## Files edited or written\n{}",
            files[start..]
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n")
        )]
    };
    let mut used: usize = first.iter().map(|x| clen(x) + 2).sum::<usize>()
        + tail.iter().map(|x| clen(x) + 2).sum::<usize>();
    let mut kept: Vec<String> = Vec::new();
    for item in rest.iter().rev() {
        if used + clen(item) + 2 > budget {
            break;
        }
        kept.insert(0, item.clone());
        used += clen(item) + 2;
    }
    let gap: Vec<String> = if kept.len() < rest.len() {
        vec![format!(
            "[... {} earlier messages omitted ...]",
            rest.len() - kept.len()
        )]
    } else {
        Vec::new()
    };
    let mut all: Vec<String> = Vec::new();
    all.extend(first.into_iter().cloned());
    all.extend(gap);
    all.extend(kept);
    all.extend(tail);
    clip(&all.join("\n\n"), budget)
}

struct Meta {
    session: String,
    tokens: i64,
    reason: String,
    digest: String,
}

fn meta_from_value(v: &Value) -> Option<Meta> {
    let o = v.as_object()?;
    Some(Meta {
        session: o.get("session").and_then(Value::as_str)?.to_string(),
        tokens: as_int(o.get("tokens")),
        reason: o.get("reason").map(py_str).unwrap_or_default(),
        digest: o.get("digest").map(py_str).unwrap_or_default(),
    })
}

fn handoff_text(meta: &Meta, full_path: &str, cli: &str) -> String {
    let (name, lookup) = if cli == "pi" {
        (
            "Pi",
            "Do not read that file whole in this session. When you need a detail that is not in the extract (a\n\
             decision, an exact error message, why something was done), search it for that term (`grep -n`) and read\n\
             only the matching lines.",
        )
    } else {
        (
            "Claude Code",
            "Do not read that file in this session. When you need a detail that\n\
             is not in the extract (a decision, an exact error message, why something was done), start a subagent with the\n\
             Agent tool and model \"haiku\", give it the path and a concrete question, and use its answer.",
        )
    };
    format!(
        r#"# Session hand-off (multica-cold-resume)

This is a fresh session. It replaces the earlier {name} session {} of this task (about
{}k tokens of context), which was not resumed because {}: resuming it would
have re-read the whole conversation uncached. Treat the extract below as your memory of the earlier work; it
can be incomplete. Before you act: read the issue comments as your instructions say, check `git status` and
`git log` of the work tree, and re-read files before you edit them.

More detail of the earlier conversation is in {} (plain text: every user message and reply, the tools
used and the files edited; no tool output). {lookup}

<handoff>
{}
</handoff>
"#,
        meta.session,
        meta.tokens / 1000,
        meta.reason,
        full_path,
        meta.digest
    )
}

/// A fresh run of `task` gets the hand-off of a session declined for it in the last 24 h.
fn fresh_run(
    env: &EnvMap,
    args: Vec<String>,
    task: &str,
    now: f64,
    cli: &str,
) -> Result<Vec<String>, String> {
    let base = state_dir(env).join(task);
    let json_path = PathBuf::from(format!("{}.json", base.to_string_lossy()));
    let Ok(meta_len) = std::fs::metadata(&json_path) else {
        return Ok(args);
    };
    let mtime = meta_len
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if now - mtime > HANDOFF_MAX_AGE {
        return Ok(args);
    }
    let meta_text = std::fs::read_to_string(&json_path).map_err(|e| e.to_string())?;
    let meta_val: Value = match serde_json::from_str(&meta_text) {
        Ok(v) => v,
        Err(_) => return Ok(args),
    };
    let Some(meta) = meta_from_value(&meta_val) else {
        return Ok(args);
    };
    let tmp_base = env
        .get("TMPDIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir(env));
    let target = tmp_base.join("multica-cold-resume");
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    let full = target.join(format!("{task}-full.md"));
    let full_src = PathBuf::from(format!("{}-full.md", base.to_string_lossy()));
    std::fs::copy(&full_src, &full).map_err(|e| e.to_string())?;
    let handoff = target.join(format!("{task}.md"));
    std::fs::write(&handoff, handoff_text(&meta, &full.to_string_lossy(), cli))
        .map_err(|e| e.to_string())?;
    log(&format!(
        "task {task}: passing the hand-off of declined session {}",
        meta.session
    ));
    let mut event = Map::new();
    event.insert("task".into(), json!(task));
    event.insert("session".into(), json!(meta.session));
    event.insert("action".into(), json!("handoff"));
    record(env, event);
    let mut out = args;
    // Pi's `--append-system-prompt` takes text or a file path (whose contents it reads).
    out.push(if cli == "pi" {
        "--append-system-prompt".into()
    } else {
        "--append-system-prompt-file".into()
    });
    out.push(handoff.to_string_lossy().into_owned());
    Ok(out)
}

fn clean_state(env: &EnvMap, now: f64) {
    let dir = state_dir(env);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "events.jsonl" {
            continue;
        }
        let path = entry.path();
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(now);
        if now - mtime > HANDOFF_MAX_AGE {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The guard of `cli`: the arguments to run it with, and the session it declines (if any).
fn guard(
    env: &EnvMap,
    cli: &str,
    args: Vec<String>,
    task: &str,
    cwd: &Path,
    now: f64,
) -> Result<(Vec<String>, Option<String>), String> {
    clean_state(env, now);
    match cli {
        "claude" => guard_claude(env, args, task, cwd, now),
        "pi" => guard_pi(env, args, task, cwd, now),
        _ => Ok((args, None)),
    }
}

fn guard_claude(
    env: &EnvMap,
    args: Vec<String>,
    task: &str,
    cwd: &Path,
    now: f64,
) -> Result<(Vec<String>, Option<String>), String> {
    let Some(sid) = arg_value(&args, &["--resume", "-r"]) else {
        return fresh_run(env, args, task, now, "claude").map(|a| (a, None));
    };
    if !SID_RE.is_match(&sid) {
        return Ok((args, None));
    }
    let cwd_text = cwd.to_string_lossy();
    let slug = NON_ALNUM.replace_all(&cwd_text, "-");
    let path = claude_dir(env)
        .join("projects")
        .join(slug.as_ref())
        .join(format!("{sid}.jsonl"));
    if !path.is_file() {
        return Ok((args, None));
    }
    let entries = load(&path)?;
    let (last_model, last_time, tokens) = last_turn(&entries, &path)?;
    if tokens < env_int(env, "COLD_RESUME_MIN_TOKENS", 150_000) {
        return Ok((args, None));
    }
    let idle = (now - last_time).max(0.0);
    let lifetime = cache_lifetime(env) as f64;
    let requested_raw = arg_value(&args, &["--model"])
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env.get("ANTHROPIC_MODEL")
                .filter(|s| !s.is_empty())
                .cloned()
        });
    let requested = normalize(requested_raw.as_deref(), env);
    let switched = model_switched(requested.as_ref(), last_model.as_deref(), env);
    if idle < lifetime && !switched {
        return Ok((args, None));
    }
    let reason = if switched {
        let last_display = last_model.clone().unwrap_or_else(|| "None".into());
        let to_display = arg_value(&args, &["--model"])
            .filter(|s| !s.is_empty())
            .or_else(|| {
                env.get("ANTHROPIC_MODEL")
                    .filter(|s| !s.is_empty())
                    .cloned()
            })
            .unwrap_or_else(|| "None".into());
        format!("the model changed from {last_display} to {to_display}")
    } else {
        idle_reason(idle)
    };
    let (items, files) = messages(&entries);
    if !decline(env, task, &sid, tokens, &reason, &items, &files) {
        return Ok((args, None));
    }
    Ok((args, Some(sid)))
}

fn idle_reason(idle: f64) -> String {
    format!(
        "it was idle for {}h{:02}m, longer than the prompt cache lasts",
        (idle / 3600.0) as i64,
        ((idle % 3600.0) / 60.0) as i64
    )
}

// --- pi ----------------------------------------------------------------------------------------

/// `(provider, model)` of the last request, when its cache was last written, its tokens.
type PiTurn = (Option<(String, String)>, f64, i64);

const PI_FILE_TOOLS: [&str; 2] = ["edit", "write"];
static PI_THINKING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":(off|minimal|low|medium|high|xhigh|max)$").unwrap());

/// Pi's prompt cache: `short` (Anthropic 5 min) unless `PI_CACHE_RETENTION=long` (1 h), each
/// with the same safety margin as Claude's; `COLD_RESUME_IDLE_MINUTES` overrides both.
fn pi_cache_lifetime(env: &EnvMap) -> i64 {
    let fixed = env_int(env, "COLD_RESUME_IDLE_MINUTES", 0);
    if fixed > 0 {
        return fixed * 60;
    }
    if env.get("PI_CACHE_RETENTION").is_some_and(|v| v == "long") {
        3600 - 120
    } else {
        300 - 60
    }
}

/// Pi session entries on the active branch, oldest first: the chain of `parentId`s from the last
/// entry (all entries when the chain is broken). The `session` header is not included.
fn pi_branch(entries: Vec<Value>) -> Vec<Value> {
    let entries: Vec<Value> = entries
        .into_iter()
        .filter(|e| e.get("type").and_then(Value::as_str) != Some("session"))
        .collect();
    let id = |e: &Value| e.get("id").and_then(Value::as_str).map(str::to_string);
    let by_id: std::collections::HashMap<String, &Value> = entries
        .iter()
        .filter_map(|e| id(e).map(|i| (i, e)))
        .collect();
    let mut chain = Vec::new();
    let mut cur = entries.last();
    while let Some(e) = cur {
        chain.push(e.clone());
        if chain.len() > entries.len() {
            return entries;
        }
        cur = e
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|p| by_id.get(p).copied());
    }
    chain.reverse();
    // A root without a known parent ends the chain; anything else means it is broken.
    if chain
        .first()
        .is_some_and(|e| e.get("parentId").is_some_and(|p| !p.is_null()))
    {
        return entries;
    }
    chain
}

fn pi_time(entry: &Value) -> Option<f64> {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .map(|s| s.replace('Z', "+00:00"))
        .and_then(|s| clock::parse_rfc3339(&s))
        .or_else(|| {
            entry
                .get("message")
                .and_then(|m| m.get("timestamp"))
                .and_then(Value::as_f64)
                .map(|ms| ms / 1000.0)
        })
}

fn pi_usage_tokens(usage: Option<&Value>) -> i64 {
    let Some(u) = usage else { return 0 };
    let total = as_int(u.get("totalTokens"));
    if total > 0 {
        return total;
    }
    ["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .map(|k| as_int(u.get(*k)))
        .sum()
}

/// The last request of a Pi session: its `(provider, model)`, when the prompt cache was last
/// written or refreshed (an assistant reply, or a later cache-warming `usage` entry) and its
/// context size in tokens (the file size / 4 without usage).
fn pi_last_turn(entries: &[Value], path: &Path) -> Result<PiTurn, String> {
    let (mtime, size) = file_time_size(path)?;
    let mut refreshed: Option<f64> = None;
    for e in entries.iter().rev() {
        match e.get("type").and_then(Value::as_str) {
            Some("usage") => {
                if refreshed.is_none() && pi_usage_tokens(e.get("usage")) > 0 {
                    refreshed = pi_time(e);
                }
            }
            Some("message") => {
                let Some(msg) = e.get("message").and_then(Value::as_object) else {
                    continue;
                };
                if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let tokens = pi_usage_tokens(msg.get("usage"));
                if tokens == 0 {
                    continue;
                }
                let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let model = Some((s("provider"), s("model"))).filter(|(_, m)| !m.is_empty());
                let ts = pi_time(e).unwrap_or(mtime);
                return Ok((model, refreshed.map_or(ts, |r| r.max(ts)), tokens));
            }
            _ => {}
        }
    }
    Ok((None, mtime, size / 4))
}

/// Whether `--model <requested>` names another model than the session's last `(provider, model)`.
/// Pi accepts `provider/id`, a bare id and a fuzzy pattern (`sonnet`), optionally with a
/// `:<thinking>` suffix: only a request that matches neither counts as a switch.
fn pi_model_switched(requested: Option<&str>, last: Option<&(String, String)>) -> bool {
    let (Some(requested), Some((provider, model))) = (requested, last) else {
        return false;
    };
    let req = PI_THINKING_RE
        .replace(&requested.trim().to_lowercase(), "")
        .into_owned();
    let (provider, model) = (provider.to_lowercase(), model.to_lowercase());
    if req.is_empty() || req == model || model.contains(&req) {
        return false;
    }
    if let Some(id) = req.strip_prefix(&format!("{provider}/")) {
        return !(id == model || model.contains(id));
    }
    true
}

fn pi_messages(entries: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut items = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for e in entries {
        if e.get("type").and_then(Value::as_str) == Some("compaction") {
            let summary = e.get("summary").map(py_str).unwrap_or_default();
            if !summary.trim().is_empty() {
                items.push(format!(
                    "## Summary of the conversation before a compaction\n{}",
                    clip(&summary, 6000)
                ));
            }
            continue;
        }
        if e.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = e.get("message").and_then(Value::as_object) else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let blocks: Vec<Value> = match msg.get("content") {
            Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        let mut parts: Vec<String> = Vec::new();
        for b in &blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = b.get("text").map(py_str).unwrap_or_default();
                    let text = text.trim();
                    if !text.is_empty() {
                        parts.push(clip(text, if role == "user" { 6000 } else { 4000 }));
                    }
                }
                Some("toolCall") if role == "assistant" => {
                    let inp = b.get("arguments").and_then(Value::as_object);
                    let name = b.get("name").map(py_str).unwrap_or_else(|| "None".into());
                    parts.push(tool_line(&name, inp));
                    if PI_FILE_TOOLS.contains(&name.as_str())
                        && let Some(fp) = inp.and_then(|i| i.get("path")).filter(|v| is_truthy(v))
                    {
                        let fp = py_str(fp);
                        if !files.contains(&fp) {
                            files.push(fp);
                        }
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            let label = if role == "user" { "User" } else { "Agent" };
            items.push(format!("## {label}\n{}", parts.join("\n")));
        }
    }
    (items, files)
}

/// Pi: Multica passes `--session <file>` on every run; a fresh run gets an empty file, a resume the
/// earlier transcript. The declined session is named by its file path.
fn guard_pi(
    env: &EnvMap,
    args: Vec<String>,
    task: &str,
    cwd: &Path,
    now: f64,
) -> Result<(Vec<String>, Option<String>), String> {
    let Some(session) = arg_value(&args, &["--session"]).filter(|s| !s.is_empty()) else {
        return fresh_run(env, args, task, now, "pi").map(|a| (a, None));
    };
    let path = cwd.join(&session);
    if !path.is_file() {
        return Ok((args, None));
    }
    let entries = pi_branch(load(&path)?);
    if !entries
        .iter()
        .any(|e| e.get("type").and_then(Value::as_str) == Some("message"))
    {
        return fresh_run(env, args, task, now, "pi").map(|a| (a, None));
    }
    let (last_model, last_time, tokens) = pi_last_turn(&entries, &path)?;
    if tokens < env_int(env, "COLD_RESUME_MIN_TOKENS", 150_000) {
        return Ok((args, None));
    }
    let idle = (now - last_time).max(0.0);
    let requested = arg_value(&args, &["--model"]).filter(|s| !s.is_empty());
    let switched = pi_model_switched(requested.as_deref(), last_model.as_ref());
    if idle < pi_cache_lifetime(env) as f64 && !switched {
        return Ok((args, None));
    }
    let reason = if switched {
        let (provider, model) = last_model.clone().unwrap_or_default();
        format!(
            "the model changed from {provider}/{model} to {}",
            requested.unwrap_or_default()
        )
    } else {
        idle_reason(idle)
    };
    let (items, files) = pi_messages(&entries);
    if !decline(env, task, &session, tokens, &reason, &items, &files) {
        return Ok((args, None));
    }
    Ok((args, Some(session)))
}

/// Stores the hand-off of declined session `sid` for `task` and records the decline. `false` when
/// the hand-off cannot be stored: the caller then resumes unchanged.
fn decline(
    env: &EnvMap,
    task: &str,
    sid: &str,
    tokens: i64,
    reason: &str,
    items: &[String],
    files: &[String],
) -> bool {
    let meta = Meta {
        session: sid.to_string(),
        tokens,
        reason: reason.to_string(),
        digest: digest(items, files, DIGEST_CHARS),
    };
    let dir = state_dir(env);
    let base = dir.join(task);
    let store = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let mut full_parts = items.to_vec();
        if !files.is_empty() {
            full_parts.push(format!(
                "## Files edited or written\n{}",
                files
                    .iter()
                    .map(|f| format!("- {f}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }
        let full_path = PathBuf::from(format!("{}-full.md", base.to_string_lossy()));
        std::fs::write(&full_path, format!("{}\n", full_parts.join("\n\n")))?;
        let meta_value = json!({
            "session": meta.session,
            "tokens": meta.tokens,
            "reason": meta.reason,
            "digest": meta.digest,
        });
        let json_path = PathBuf::from(format!("{}.json", base.to_string_lossy()));
        std::fs::write(&json_path, json_python(&meta_value))?;
        Ok(())
    };
    if let Err(e) = store() {
        log(&format!(
            "cannot store the hand-off ({e}), resuming unchanged"
        ));
        return false;
    }
    log(&format!(
        "session {sid} ({}k tokens): {reason}; declining it, so Multica retries the task with a fresh session that gets a hand-off",
        tokens / 1000
    ));
    let mut event = Map::new();
    event.insert("task".into(), json!(task));
    event.insert("session".into(), json!(sid));
    event.insert("action".into(), json!("declined"));
    event.insert("tokens".into(), json!(tokens));
    event.insert("reason".into(), json!(reason));
    record(env, event);
    true
}

/// What the CLI prints when it refuses a resume, the phrase Multica retries fresh on.
fn refusal(cli: &str, sid: &str, cwd: &Path) -> String {
    if cli == "pi" {
        format!(
            "Stored session working directory does not exist: (multica-cold-resume declined {sid})\nCurrent working directory: {}",
            cwd.display()
        )
    } else {
        format!("No conversation found with session ID: {sid}")
    }
}

pub fn main_cold_resume(args: Vec<String>) -> ! {
    let env: EnvMap = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let cli = env
        .get("COLD_RESUME_CLI")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "claude".into());
    let cmd = match next_command(&env, &cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let task = task_id(&env);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let now = clock::now();
    let original = args.clone();
    let mut args = args;
    let mut decline: Option<String> = None;
    let mode = env
        .get("COLD_RESUME")
        .map(|s| s.to_lowercase())
        .unwrap_or_else(|| "on".into());
    if !["off", "0", "false", "no"].contains(&mode.as_str()) && !task.is_empty() {
        match guard(&env, &cli, args.clone(), &task, &cwd, now) {
            Ok((new_args, declined)) => {
                args = new_args;
                decline = declined;
            }
            Err(e) => {
                log(&format!("internal error, running unchanged: {e}"));
                args = original;
            }
        }
    }
    if let Some(sid) = decline {
        eprintln!("{}", refusal(&cli, &sid, &cwd));
        std::process::exit(1);
    }
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&cmd).args(&args).exec();
    log(&format!("cannot run {cmd}: {err}"));
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn normalizes_models_and_detects_switches() {
        let e = env(&[]);
        assert_eq!(
            normalize(Some("claude-opus-5-5[1m]"), &e),
            Some(ModelKey::Exact("claude-opus-5-5".into()))
        );
        assert_eq!(
            normalize(Some("sonnet[1m]"), &e),
            Some(ModelKey::Family("sonnet".into()))
        );
        let last = Some("claude-opus-5-5");
        assert!(!model_switched(
            Some(&ModelKey::Family("opus".into())),
            last,
            &e
        ));
        assert!(model_switched(
            Some(&ModelKey::Exact("claude-sonnet-5-5".into())),
            last,
            &e
        ));
        assert!(!model_switched(
            Some(&ModelKey::Exact("claude-opus-5-5".into())),
            last,
            &e
        ));
        assert!(!model_switched(
            Some(&ModelKey::Family("sonnet".into())),
            Some("sonnet"),
            &e
        ));
        assert!(model_switched(
            Some(&ModelKey::Family("sonnet".into())),
            Some("opus"),
            &e
        ));
    }

    #[test]
    fn resolves_per_agent_claude_home() {
        let e = env(&[
            ("MULTICA_AGENT_ID", "agent-1"),
            ("AGENT_SANDBOX_HOMES", "/data/agent-homes"),
            ("CLAUDE_CONFIG_DIR", "/home/agent/.claude"),
        ]);
        assert_eq!(
            claude_dir(&e),
            PathBuf::from("/data/agent-homes/agent-1/.claude")
        );
        let probe = env(&[("CLAUDE_CONFIG_DIR", "/tmp/probe/.claude")]);
        assert_eq!(claude_dir(&probe), PathBuf::from("/tmp/probe/.claude"));
        let custom = env(&[
            ("MULTICA_AGENT_ID", "agent-1"),
            ("AGENT_SANDBOX_HOMES", "/data/agent-homes"),
            ("CLAUDE_CONFIG_DIR", "/tmp/custom/.claude"),
        ]);
        assert_eq!(claude_dir(&custom), PathBuf::from("/tmp/custom/.claude"));
    }

    #[test]
    fn cache_lifetime_modes() {
        assert_eq!(cache_lifetime(&env(&[])), 3480);
        assert_eq!(
            cache_lifetime(&env(&[("ANTHROPIC_API_KEY", "sk-test")])),
            240
        );
        assert_eq!(
            cache_lifetime(&env(&[("COLD_RESUME_IDLE_MINUTES", "30")])),
            1800
        );
        assert_eq!(
            cache_lifetime(&env(&[("CLAUDE_CODE_PROMPT_CACHE_TTL", "5m")])),
            240
        );
    }

    #[test]
    fn python_json_spacing() {
        let v = json!({"time": "t", "action": "declined", "tokens": 3});
        assert_eq!(
            json_python(&v),
            r#"{"action": "declined", "time": "t", "tokens": 3}"#
        );
    }

    #[test]
    fn message_extract_excludes_tool_output_and_sidechains() {
        let entries = vec![
            json!({"type": "user", "message": {"role": "user", "content": "ORIGINAL-TASK"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "I will edit parser.py"},
                {"type": "tool_use", "name": "Edit", "input": {"file_path": "/repo/parser.py"}}
            ]}}),
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "content": "TOOL-OUTPUT-SHOULD-NOT-APPEAR"}
            ]}}),
            json!({"type": "user", "message": {"role": "user", "content": "LATEST"}}),
        ];
        let (items, files) = messages(&entries);
        assert_eq!(files, ["/repo/parser.py"]);
        let d = digest(&items, &files, DIGEST_CHARS);
        assert!(d.contains("ORIGINAL-TASK"));
        assert!(d.contains("LATEST"));
        assert!(d.contains("/repo/parser.py"));
        assert!(!d.contains("TOOL-OUTPUT"));
    }

    #[test]
    fn pi_model_switches_and_cache_lifetime() {
        let last = ("anthropic".to_string(), "claude-opus-5-5".to_string());
        for same in [
            "claude-opus-5-5",
            "anthropic/claude-opus-5-5",
            "opus",
            "opus:high",
        ] {
            assert!(!pi_model_switched(Some(same), Some(&last)), "{same}");
        }
        for other in ["claude-sonnet-5-5", "openai/claude-opus-5-5", "gpt-6"] {
            assert!(pi_model_switched(Some(other), Some(&last)), "{other}");
        }
        assert!(!pi_model_switched(None, Some(&last)));
        assert!(!pi_model_switched(Some("gpt-6"), None));
        assert_eq!(pi_cache_lifetime(&env(&[])), 240);
        assert_eq!(
            pi_cache_lifetime(&env(&[("PI_CACHE_RETENTION", "long")])),
            3480
        );
        assert_eq!(
            pi_cache_lifetime(&env(&[("COLD_RESUME_IDLE_MINUTES", "30")])),
            1800
        );
    }

    fn pi_session(dir: &Path, age: f64, model: &str) -> PathBuf {
        let ts = clock::iso_utc(clock::now() - age);
        let lines = [
            json!({"type": "session", "version": 3, "id": "s", "timestamp": ts, "cwd": "/w"}),
            json!({"type": "message", "id": "a", "parentId": null, "timestamp": ts,
                   "message": {"role": "user", "content": "ORIGINAL-TASK"}}),
            json!({"type": "message", "id": "b", "parentId": "a", "timestamp": ts,
                   "message": {"role": "assistant", "content": [{"type": "text", "text": "ABANDONED"}],
                               "provider": "anthropic", "model": model,
                               "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2}}}),
            json!({"type": "message", "id": "c", "parentId": "a", "timestamp": ts,
                   "message": {"role": "assistant", "content": [
                       {"type": "text", "text": "I will edit parser.py"},
                       {"type": "toolCall", "id": "t", "name": "edit", "arguments": {"path": "/w/parser.py"}}],
                               "provider": "anthropic", "model": model,
                               "usage": {"input": 10, "output": 20, "cacheRead": 200000, "cacheWrite": 0}}}),
            json!({"type": "message", "id": "d", "parentId": "c", "timestamp": ts,
                   "message": {"role": "toolResult", "toolCallId": "t", "toolName": "edit",
                               "content": [{"type": "text", "text": "TOOL-OUTPUT"}]}}),
        ];
        let path = dir.join("s.jsonl");
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, text.join("\n") + "\n").unwrap();
        path
    }

    #[test]
    fn pi_guard_declines_a_cold_session_and_hands_it_off() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let tmp = dir.path().join("tmp");
        let e = env(&[
            ("COLD_RESUME_STATE_DIR", state.to_str().unwrap()),
            ("TMPDIR", tmp.to_str().unwrap()),
        ]);
        let session = pi_session(dir.path(), 600.0, "claude-opus-5-5");
        let s = session.to_string_lossy().into_owned();
        let args = |extra: &[&str]| -> Vec<String> {
            ["-p", "--mode", "json", "--session", &s]
                .iter()
                .chain(extra)
                .map(|a| a.to_string())
                .collect()
        };
        let now = clock::now();
        // a warm session (long retention) resumes unchanged
        let warm = env(&[
            ("COLD_RESUME_STATE_DIR", state.to_str().unwrap()),
            ("PI_CACHE_RETENTION", "long"),
        ]);
        let (out, declined) = guard(&warm, "pi", args(&[]), "task1", dir.path(), now).unwrap();
        assert_eq!((out, declined), (args(&[]), None));
        // ... unless the model changes
        let (_, declined) = guard(
            &warm,
            "pi",
            args(&["--model", "gpt-6"]),
            "task1",
            dir.path(),
            now,
        )
        .unwrap();
        assert_eq!(declined.as_deref(), Some(s.as_str()));
        // idle longer than the short cache: declined
        let (_, declined) = guard(&e, "pi", args(&[]), "task1", dir.path(), now).unwrap();
        assert_eq!(declined.as_deref(), Some(s.as_str()));
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(state.join("task1.json")).unwrap())
                .unwrap();
        assert_eq!(meta["tokens"], json!(200030));
        let d = meta["digest"].as_str().unwrap();
        assert!(d.contains("ORIGINAL-TASK") && d.contains("/w/parser.py"));
        assert!(!d.contains("TOOL-OUTPUT") && !d.contains("ABANDONED"));
        assert!(
            refusal("pi", &s, dir.path())
                .contains("Stored session working directory does not exist")
        );
        // the fresh retry (an empty session file) gets the hand-off
        let fresh = dir.path().join("fresh.jsonl");
        std::fs::write(&fresh, "").unwrap();
        let f = fresh.to_string_lossy().into_owned();
        let (out, declined) = guard(
            &e,
            "pi",
            vec!["--session".into(), f.clone()],
            "task1",
            dir.path(),
            now,
        )
        .unwrap();
        assert_eq!(declined, None);
        let handoff = tmp.join("multica-cold-resume/task1.md");
        assert_eq!(
            out,
            [
                "--session".to_string(),
                f,
                "--append-system-prompt".into(),
                handoff.to_string_lossy().into_owned()
            ]
        );
        let text = std::fs::read_to_string(handoff).unwrap();
        assert!(text.contains("earlier Pi session") && text.contains("ORIGINAL-TASK"));
        // other CLIs pass through
        let (out, declined) = guard(&e, "omp", args(&[]), "task1", dir.path(), now).unwrap();
        assert_eq!((out, declined), (args(&[]), None));
    }
}
