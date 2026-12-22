//! Dedicated per-agent auto-compact threshold (agents map `autoCompactThreshold`, set on the
//! portal's Agents page), translated at task start into each CLI's own setting.
//!
//! Auto compact always stays on: there is no switch to turn it off, and a CLI whose config the
//! threshold is written to also gets compaction explicitly enabled. The value is a share of the
//! context window (`"80%"`) or a token count (`"150000"`); without one the CLI's default applies.
//!
//! | CLI | percent | tokens |
//! |---|---|---|
//! | `claude` | `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` | `CLAUDE_CODE_AUTO_COMPACT_WINDOW` (100k–1M) |
//! | `codex` | tokens from the model's window | `-c model_auto_compact_token_limit=N` |
//! | `pi` | `compaction.reserveTokens` = window − threshold in `<workdir>/.pi/settings.json` | same |
//! | `omp` | `--config=<overlay>` with `compaction.thresholdPercent` | `compaction.thresholdTokens` |
//!
//! When a conversion needs the model's window and it is unknown, the CLI's default is kept and a
//! warning is printed.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::context;
use crate::env_profile::{agent_home, files_dir, info, warn, write_private};
use crate::profiles::EnvMap;

/// Where Claude Code accepts an auto-compact window.
const CLAUDE_WINDOW: (u64, u64) = (100_000, 1_000_000);
/// Records what fleet wrote into a task's Pi project settings, to undo it later.
const PI_MARKER: &str = "pi-auto-compact.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Threshold {
    /// Compact when this share (1–99) of the context window is used.
    Percent(u64),
    /// Compact when this many tokens of context are used.
    Tokens(u64),
}

impl Threshold {
    /// `"80%"` (1–99) or a token count (1,000–10,000,000), as the portal stores it.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if let Some(pct) = raw.strip_suffix('%') {
            let n: u64 = pct.trim().parse().ok()?;
            return (1..=99).contains(&n).then_some(Self::Percent(n));
        }
        let n: u64 = raw.replace(['_', ','], "").parse().ok()?;
        (1_000..=10_000_000).contains(&n).then_some(Self::Tokens(n))
    }

    /// Tokens at which compaction starts in a window of `window` tokens.
    fn tokens_in(self, window: u64) -> u64 {
        match self {
            Self::Percent(p) => window * p / 100,
            Self::Tokens(n) => n,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Percent(p) => format!("{p}%"),
            Self::Tokens(n) => format!("{n} tokens"),
        }
    }
}

/// Paths and lookups of one task, so the translation is testable without a real task.
pub struct Task<'a> {
    pub cwd: PathBuf,
    pub files: PathBuf,
    pub home: PathBuf,
    pub env: &'a EnvMap,
}

impl Task<'_> {
    fn var(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }
}

/// Applies `raw` (the agents-map value, `None` = CLI default) for `cli`; returns the new args.
pub fn apply(env: &mut EnvMap, cli: &str, args: Vec<String>, raw: Option<&str>) -> Vec<String> {
    let threshold = match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(r) => match Threshold::parse(r) {
            Some(t) => Some(t),
            None => {
                warn(&format!(
                    "auto-compact threshold '{r}' is not a percentage (1%-99%) or a token count \
                     (1000-10000000): using the CLI's default"
                ));
                None
            }
        },
    };
    if threshold.is_none() && cli != "pi" {
        return args;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return args;
    };
    let snapshot = env.clone();
    let task = Task {
        cwd,
        files: if matches!(cli, "omp" | "pi") {
            files_dir()
        } else {
            PathBuf::new()
        },
        home: agent_home(&snapshot)
            .or_else(|| snapshot.get("HOME").map(PathBuf::from))
            .unwrap_or_default(),
        env: &snapshot,
    };
    match translate(env, cli, args, threshold, &task) {
        Ok((args, note)) => {
            if !note.is_empty() {
                info(&note);
            }
            args
        }
        Err((args, message)) => {
            warn(&message);
            args
        }
    }
}

type Outcome = Result<(Vec<String>, String), (Vec<String>, String)>;

/// The per-CLI translation; `Ok` carries an info note, `Err` a warning (the CLI default stays).
pub fn translate(
    env: &mut EnvMap,
    cli: &str,
    args: Vec<String>,
    threshold: Option<Threshold>,
    task: &Task,
) -> Outcome {
    let Some(t) = threshold else {
        if cli == "pi" {
            undo_pi(&task.cwd, &task.files);
        }
        return Ok((args, String::new()));
    };
    let applied = |what: String| format!("auto-compact threshold {} for {cli}: {what}", t.label());
    match cli {
        "claude" => {
            env.remove("DISABLE_AUTO_COMPACT");
            match t {
                Threshold::Percent(p) => {
                    env.remove("CLAUDE_CODE_AUTO_COMPACT_WINDOW");
                    env.insert("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), p.to_string());
                    Ok((
                        args,
                        applied(format!("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE={p}")),
                    ))
                }
                Threshold::Tokens(n) => {
                    let w = n.clamp(CLAUDE_WINDOW.0, CLAUDE_WINDOW.1);
                    env.remove("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE");
                    env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), w.to_string());
                    let clamped = if w == n {
                        String::new()
                    } else {
                        " (Claude Code accepts 100000-1000000)".into()
                    };
                    Ok((
                        args,
                        applied(format!("CLAUDE_CODE_AUTO_COMPACT_WINDOW={w}{clamped}")),
                    ))
                }
            }
        }
        "codex" => {
            let tokens = match t {
                Threshold::Tokens(n) => n,
                Threshold::Percent(_) => match codex_window(&args, task) {
                    Some(w) => t.tokens_in(w),
                    None => return Err((args, unknown_window(cli, t))),
                },
            };
            let mut out = vec![
                "-c".to_string(),
                format!("model_auto_compact_token_limit={tokens}"),
            ];
            out.extend(args);
            Ok((
                out,
                applied(format!("model_auto_compact_token_limit={tokens}")),
            ))
        }
        "pi" => {
            let Some(w) = pi_window(&args, task) else {
                undo_pi(&task.cwd, &task.files);
                return Err((args, unknown_window(cli, t)));
            };
            let at = t.tokens_in(w);
            if at == 0 || at >= w {
                undo_pi(&task.cwd, &task.files);
                return Err((
                    args,
                    format!(
                        "auto-compact threshold {} is not below the model's {w}-token window: \
                         using Pi's default",
                        t.label()
                    ),
                ));
            }
            let reserve = w - at;
            match write_pi(&task.cwd, &task.files, reserve) {
                Ok(()) => Ok((args, applied(format!("compaction.reserveTokens={reserve}")))),
                Err(e) => Err((args, format!("auto-compact threshold not set for pi: {e}"))),
            }
        }
        "omp" => {
            let key = match t {
                Threshold::Percent(p) => format!("thresholdPercent: {p}"),
                Threshold::Tokens(n) => format!("thresholdTokens: {n}"),
            };
            let path = task.files.join("omp-auto-compact.yml");
            let text = format!(
                "# generated by agent-env-profile: the agent's auto-compact threshold\n\
                 compaction:\n  enabled: true\n  {key}\n"
            );
            if let Err(e) = write_private(&path, &text) {
                return Err((args, format!("auto-compact threshold not set for omp: {e}")));
            }
            let mut out = vec![format!("--config={}", path.display())];
            out.extend(args);
            Ok((out, applied(format!("compaction.{key}"))))
        }
        _ => Ok((args, String::new())),
    }
}

fn unknown_window(cli: &str, t: Threshold) -> String {
    format!(
        "auto-compact threshold {} for {cli} needs the model's context window, which is unknown \
         at task start: using the CLI's default",
        t.label()
    )
}

/// Value of `--model x`, `--model=x`, `-m x` (before a `--`).
fn model_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if a == "--model" || a == "-m" {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix("--model=") {
            return Some(v.to_string());
        }
    }
    None
}

fn codex_window(args: &[String], task: &Task) -> Option<u64> {
    let mut model = model_arg(args);
    if model.is_none() {
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if (a == "-c" || a == "--config")
                && let Some(v) = it.next().and_then(|kv| kv.strip_prefix("model="))
            {
                model = Some(v.trim_matches(['"', '\'']).to_string());
            }
        }
    }
    if model.is_none() {
        let home = task
            .var("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| task.home.join(".codex"));
        let text = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
        model = text
            .lines()
            .take_while(|l| !l.trim_start().starts_with('['))
            .find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == "model").then(|| v.trim().trim_matches(['"', '\'']).to_string())
            });
    }
    context::window_of_model(&model?)
}

fn pi_window(args: &[String], task: &Task) -> Option<u64> {
    let model = model_arg(args)?;
    let (provider, id) = match model.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => (
            arg_after(args, "--provider").unwrap_or_default(),
            model.clone(),
        ),
    };
    let dir = task
        .var("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| task.home.join(".pi/agent"));
    std::fs::read_to_string(dir.join("models.json"))
        .ok()
        .and_then(|j| context::pi_catalog_window(&j, &provider, &id))
        .or_else(|| context::window_of_model(&id))
}

fn arg_after(args: &[String], flag: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == flag {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
            return Some(v.to_string());
        }
    }
    None
}

fn read_object(path: &Path) -> Result<Map<String, Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) if t.trim().is_empty() => Ok(Map::new()),
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(Value::Object(o)) => Ok(o),
            _ => Err(format!("{} is not a JSON object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn write_json(path: &Path, data: &Map<String, Value>) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(&Value::Object(data.clone())).unwrap_or_default();
    std::fs::write(path, format!("{text}\n"))
}

/// Sets `compaction.enabled = true` and `compaction.reserveTokens` in the task's Pi project
/// settings, keeping everything else; the marker remembers the previous values for [`undo_pi`].
fn write_pi(cwd: &Path, files: &Path, reserve: u64) -> Result<(), String> {
    let dir = cwd.join(".pi");
    let path = dir.join("settings.json");
    let marker = files.join(PI_MARKER);
    let mut data = read_object(&path)?;
    let mut previous = read_object(&marker).unwrap_or_default();
    let compaction = data.entry("compaction").or_insert_with(|| json!({}));
    if !compaction.is_object() {
        *compaction = json!({});
    }
    let c = compaction.as_object_mut().expect("object");
    if previous.is_empty() {
        for key in ["enabled", "reserveTokens"] {
            previous.insert(key.into(), c.get(key).cloned().unwrap_or(Value::Null));
        }
    }
    c.insert("enabled".into(), json!(true));
    c.insert("reserveTokens".into(), json!(reserve));
    previous.insert("written".into(), json!(reserve));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    write_json(&path, &data).map_err(|e| e.to_string())?;
    write_private(
        &marker,
        &serde_json::to_string(&Value::Object(previous)).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())
}

/// Restores what [`write_pi`] changed (if the file still holds fleet's value) and drops the marker.
fn undo_pi(cwd: &Path, files: &Path) {
    let marker = files.join(PI_MARKER);
    let Ok(previous) = read_object(&marker) else {
        return;
    };
    if previous.is_empty() {
        return;
    }
    let path = cwd.join(".pi/settings.json");
    if let Ok(mut data) = read_object(&path)
        && let Some(c) = data.get_mut("compaction").and_then(Value::as_object_mut)
        && c.get("reserveTokens") == previous.get("written")
    {
        for key in ["enabled", "reserveTokens"] {
            match previous.get(key) {
                Some(Value::Null) | None => {
                    c.remove(key);
                }
                Some(v) => {
                    c.insert(key.into(), v.clone());
                }
            }
        }
        if c.is_empty() {
            data.remove("compaction");
        }
        let _ = write_json(&path, &data);
    }
    let _ = std::fs::remove_file(marker);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task<'a>(dir: &Path, env: &'a EnvMap) -> Task<'a> {
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        Task {
            cwd: dir.join("workdir"),
            files,
            home: dir.join("home"),
            env,
        }
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_percent_and_tokens() {
        assert_eq!(Threshold::parse(" 80 % "), Some(Threshold::Percent(80)));
        assert_eq!(
            Threshold::parse("150_000"),
            Some(Threshold::Tokens(150_000))
        );
        for bad in ["0%", "100%", "999", "x", "", "-1"] {
            assert_eq!(Threshold::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn claude_uses_env_and_stays_on() {
        let dir = tempfile::tempdir().unwrap();
        let snap = EnvMap::new();
        let t = task(dir.path(), &snap);
        let mut env = EnvMap::new();
        env.insert("DISABLE_AUTO_COMPACT".into(), "1".into());
        translate(&mut env, "claude", vec![], Some(Threshold::Percent(70)), &t).unwrap();
        assert_eq!(env["CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"], "70");
        assert!(!env.contains_key("DISABLE_AUTO_COMPACT"));
        translate(
            &mut env,
            "claude",
            vec![],
            Some(Threshold::Tokens(50_000)),
            &t,
        )
        .unwrap();
        assert_eq!(env["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "100000");
        assert!(!env.contains_key("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"));
    }

    #[test]
    fn codex_gets_token_limit_and_converts_percent() {
        let dir = tempfile::tempdir().unwrap();
        let snap = EnvMap::new();
        let t = task(dir.path(), &snap);
        let mut env = EnvMap::new();
        let (out, _) = translate(
            &mut env,
            "codex",
            args(&["app-server"]),
            Some(Threshold::Tokens(120_000)),
            &t,
        )
        .unwrap();
        assert_eq!(
            out,
            args(&["-c", "model_auto_compact_token_limit=120000", "app-server"])
        );
        let (out, _) = translate(
            &mut env,
            "codex",
            args(&["-m", "gpt-5.5", "app-server"]),
            Some(Threshold::Percent(50)),
            &t,
        )
        .unwrap();
        assert_eq!(out[1], "model_auto_compact_token_limit=200000");
        let (out, _) = translate(
            &mut env,
            "codex",
            args(&["app-server"]),
            Some(Threshold::Percent(50)),
            &t,
        )
        .unwrap_err();
        assert_eq!(out, args(&["app-server"]));
    }

    #[test]
    fn pi_writes_project_settings_and_undoes_them() {
        let dir = tempfile::tempdir().unwrap();
        let snap = EnvMap::new();
        let t = task(dir.path(), &snap);
        let settings = t.cwd.join(".pi/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            r#"{"theme":"dark","compaction":{"keepRecentTokens":1}}"#,
        )
        .unwrap();
        let mut env = EnvMap::new();
        let a = args(&["--model", "anthropic/claude-sonnet-4-5"]);
        translate(&mut env, "pi", a.clone(), Some(Threshold::Percent(75)), &t).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark");
        assert_eq!(
            v["compaction"],
            json!({"keepRecentTokens": 1, "enabled": true, "reserveTokens": 50_000})
        );
        translate(
            &mut env,
            "pi",
            a.clone(),
            Some(Threshold::Tokens(180_000)),
            &t,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(v["compaction"]["reserveTokens"], json!(20_000));
        translate(&mut env, "pi", a, None, &t).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"theme": "dark", "compaction": {"keepRecentTokens": 1}})
        );
        assert!(!t.files.join(PI_MARKER).exists());
    }

    #[test]
    fn omp_gets_a_config_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let snap = EnvMap::new();
        let t = task(dir.path(), &snap);
        let mut env = EnvMap::new();
        let (out, _) = translate(
            &mut env,
            "omp",
            args(&["--mode", "rpc"]),
            Some(Threshold::Percent(85)),
            &t,
        )
        .unwrap();
        let path = t.files.join("omp-auto-compact.yml");
        assert_eq!(out[0], format!("--config={}", path.display()));
        assert_eq!(&out[1..], &args(&["--mode", "rpc"])[..]);
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("compaction:\n  enabled: true\n  thresholdPercent: 85\n"));
    }
}
