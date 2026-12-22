//! Thin Rust wrapper around the pinned OmniSession (`omni`) binary.
//!
//! `fleet-agent handoff` uses it to read any supported CLI's local session store into the
//! redacted portable bundle format and to materialise a native target session. OmniSession is a
//! separate release binary pinned in `images/machine/Dockerfile`; tests replace it with a fake
//! executable through `OMNI_BIN`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

pub const DEFAULT_BIN: &str = "/usr/local/bin/omni";
pub const DEFAULT_STATE_DIR: &str = "/home/agent/.omnisession";

pub fn binary() -> String {
    std::env::var("OMNI_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BIN.into())
}

fn state_dir() -> String {
    std::env::var("OMNISESSION_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_STATE_DIR.into())
}

fn command(args: &[&str], env: &BTreeMap<String, String>, cwd: &Path) -> Result<String, String> {
    let bin = binary();
    let mut cmd = Command::new(&bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("OMNI_NO_UPDATE_CHECK", "1")
        .env("OMNISESSION_HOME", state_dir())
        .env(
            "HOME",
            std::env::var("HOME").unwrap_or_else(|_| "/home/agent".into()),
        );
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| format!("cannot run {bin}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{bin} {} failed ({}): {}",
            args.join(" "),
            out.status,
            err.trim().chars().take(400).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Environment that points OmniSession at one agent's per-agent home.
pub fn home_env(cli: &str, home: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let home = home.to_string_lossy().to_string();
    env.insert("HOME".into(), home.clone());
    match cli {
        "claude" => {
            env.insert("CLAUDE_CONFIG_DIR".into(), format!("{home}/.claude"));
        }
        "codex" => {
            env.insert("CODEX_HOME".into(), format!("{home}/.codex"));
        }
        "pi" => {
            env.insert("PI_CODING_AGENT_DIR".into(), format!("{home}/.pi/agent"));
            env.insert(
                "PI_CODING_AGENT_SESSION_DIR".into(),
                format!("{home}/.pi/agent/sessions"),
            );
        }
        "omp" => {
            env.insert("PI_CODING_AGENT_DIR".into(), format!("{home}/.omp/agent"));
            env.insert(
                "OMP_SESSION_DIR".into(),
                format!("{home}/.omp/agent/sessions"),
            );
        }
        _ => {}
    }
    env
}

fn collect_jsonl_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_jsonl_files(&p, out);
        } else if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

/// Newest session reference of one CLI in its home: `(provider:id, source_path)`.
/// With `since` (Unix seconds), only a session in this task's workspace and created/updated no
/// earlier than that task start (with 5 s clock tolerance) is accepted, so concurrent tasks of
/// the same agent or an unrelated older session are never exported.
pub fn newest_session(
    cli: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    since: Option<f64>,
) -> Result<Option<(String, Option<String>)>, String> {
    let out = command(
        &[
            "--json",
            "list",
            "--provider",
            cli,
            "--all-projects",
            "--limit",
            "50",
        ],
        env,
        cwd,
    )?;
    let v: Value = serde_json::from_str(&out).map_err(|e| format!("omni list JSON: {e}"))?;
    let sessions = v.get("sessions").and_then(Value::as_array);
    for row in sessions.into_iter().flatten() {
        let Some(session) = row.get("session").and_then(Value::as_str) else {
            continue;
        };
        let source = row
            .get("source_path")
            .and_then(Value::as_str)
            .map(String::from);
        let project_match = row
            .get("project_path")
            .and_then(Value::as_str)
            .map(|p| same_path(Path::new(p), cwd));
        // Never another project's session (another task of the same agent), also when the
        // task's start time is unknown and only the project identifies this task's session.
        if project_match == Some(false) {
            continue;
        }
        if let Some(since) = since {
            let updated = row
                .get("updated_at")
                .or_else(|| row.get("created_at"))
                .and_then(Value::as_str)
                .and_then(crate::clock::parse_rfc3339)
                .or_else(|| {
                    source.as_deref().and_then(|p| {
                        std::fs::metadata(p)
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs_f64())
                    })
                });
            match (updated, project_match) {
                (Some(t), _) if t + 5.0 >= since => {}
                // No timestamp on the session row, but its workspace matches this task: accept.
                (None, Some(true)) => {}
                _ => continue,
            }
        }
        return Ok(Some((session.to_string(), source)));
    }
    Ok(None)
}

/// Export one session into a redacted portable bundle file. Never overwrites an existing file.
pub fn export(
    session: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    out: &Path,
) -> Result<(), String> {
    if out.exists() {
        return Err(format!("bundle {} already exists", out.display()));
    }
    command(&["export", session, "-o", &out.to_string_lossy()], env, cwd)?;
    if out.is_file() {
        Ok(())
    } else {
        Err(format!("omni export did not create {}", out.display()))
    }
}

/// Export the full redacted Markdown transcript.
pub fn markdown(
    session: &str,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    out: &Path,
) -> Result<(), String> {
    if out.exists() {
        return Err(format!("transcript {} already exists", out.display()));
    }
    command(
        &["markdown", session, "-o", &out.to_string_lossy()],
        env,
        cwd,
    )?;
    if out.is_file() {
        Ok(())
    } else {
        Err(format!("omni markdown did not create {}", out.display()))
    }
}

/// Import a portable bundle into OmniSession's local store; returns `imported:<uuid>`.
pub fn import_bundle(
    bundle: &Path,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<String, String> {
    let out = command(&["--json", "import", &bundle.to_string_lossy()], env, cwd)?;
    let v: Value = serde_json::from_str(&out).map_err(|e| format!("omni import JSON: {e}"))?;
    v.get("session")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("imported:"))
        .map(String::from)
        .ok_or_else(|| "omni import did not return imported:<uuid>".into())
}

/// Materialise a native session in `target_cli`'s home from an imported bundle.
/// Returns `provider:id` (or the session path for Pi/OMP) and the native file path when relevant.
pub fn materialize(
    imported: &str,
    target_cli: &str,
    target_home: &Path,
    cwd: &Path,
) -> Result<String, String> {
    let env = home_env(target_cli, target_home);
    let sessions_dir = if matches!(target_cli, "pi" | "omp") {
        Some(if target_cli == "pi" {
            target_home.join(".pi/agent/sessions")
        } else {
            target_home.join(".omp/agent/sessions")
        })
    } else {
        None
    };
    let mut before: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &sessions_dir {
        collect_jsonl_files(dir, &mut before);
    }
    let out = command(
        &[
            "resume",
            imported,
            "--in",
            target_cli,
            "--materialize-only",
            "--allow-workspace-mismatch",
        ],
        &env,
        cwd,
    )?;
    let created = out
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("Created and verified "))
        .map(|s| s.trim().trim_end_matches('.').to_string())
        .ok_or_else(|| {
            format!(
                "omni resume returned no materialized session: {}",
                out.trim().chars().take(300).collect::<String>()
            )
        })?;
    if !created.contains(':') {
        return Err(format!(
            "unexpected materialized session reference {created:?}"
        ));
    }
    // Pi/OMP name the target session file in the CLI arguments (`--session <path>`); resolve the
    // one file created by this materialization instead of guessing from the newest file in the
    // shared per-agent home (parallel tasks could race).
    if let Some(dir) = &sessions_dir {
        let mut after: Vec<PathBuf> = Vec::new();
        collect_jsonl_files(dir, &mut after);
        let mut added: Vec<PathBuf> = after.into_iter().filter(|p| !before.contains(p)).collect();
        added.sort();
        return match added.as_slice() {
            [path] => Ok(path.to_string_lossy().into_owned()),
            _ => Err(format!(
                "omni materialize created {} Pi/OMP session files; cannot pick one safely",
                added.len()
            )),
        };
    }
    Ok(created)
}

/// `fleet-agent history`: bounded lookups over the task's `handoff/transcript.md`.
pub fn history(args: &[String]) -> Result<String, String> {
    let mut workdir = std::env::var("MULTICA_TASK_WORKDIR").unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into())
    });
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--workdir" && i + 1 < args.len() {
            workdir = args[i + 1].clone();
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    let wd = PathBuf::from(&workdir);
    let candidates = [
        wd.join("handoff/transcript.md"),
        wd.join("../handoff/transcript.md"),
    ];
    let file = candidates
        .iter()
        .find(|p| p.is_file())
        .ok_or_else(|| format!("no handoff/transcript.md found from {workdir}"))?;
    let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    let Some(cmd) = rest.first().map(String::as_str) else {
        return Ok("usage: fleet-history search <query> | show [chars]".into());
    };
    match cmd {
        "search" => {
            let query = rest[1..].join(" ").to_lowercase();
            if query.is_empty() {
                return Err("usage: fleet-history search <query>".into());
            }
            let lines: Vec<String> = text
                .lines()
                .filter(|l| l.to_lowercase().contains(&query))
                .take(20)
                .map(|l| l.chars().take(400).collect::<String>())
                .collect();
            if lines.is_empty() {
                Ok(format!("no match for {query:?}"))
            } else {
                Ok(lines.join("\n"))
            }
        }
        "show" => {
            let limit = rest
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(8_000);
            Ok(text.chars().take(limit).collect())
        }
        _ => Err("usage: fleet-history search <query> | show [chars]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake(dir: &Path, script: &str) -> String {
        let path = dir.join("omni");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn maps_agent_homes() {
        let env = home_env("claude", Path::new("/data/agent-homes/a1"));
        assert_eq!(env["CLAUDE_CONFIG_DIR"], "/data/agent-homes/a1/.claude");
        let env = home_env("pi", Path::new("/data/agent-homes/a1"));
        assert_eq!(
            env["PI_CODING_AGENT_SESSION_DIR"],
            "/data/agent-homes/a1/.pi/agent/sessions"
        );
    }

    #[test]
    fn exports_imports_and_materializes_with_fake_binary() {
        let t = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
case "$1" in
  --json) cmd="$2"; shift 2;;
  *) cmd="$1"; shift;;
esac
case "$cmd" in
  list) echo '{"sessions":[{"session":"claude:other","source_path":"/x/other.jsonl","updated_at":"2026-12-19T00:00:00Z","project_path":"/elsewhere"},{"session":"claude:s1","source_path":"/x/s1.jsonl","updated_at":"2026-12-18T00:00:00Z","project_path":"__DIR__"}]}';;
  export) out=""; while [ $# -gt 0 ]; do [ "$1" = -o ] && out="$2"; shift; done; echo bundle > "$out";;
  markdown) out=""; while [ $# -gt 0 ]; do [ "$1" = -o ] && out="$2"; shift; done; echo '# transcript' > "$out";;
  import) echo '{"session":"imported:11111111-2222-3333-4444-555555555555"}';;
  resume) echo 'Created and verified claude:s2.';;
  *) exit 1;;
esac
"#;
        let script = script.replace("__DIR__", &t.path().display().to_string());
        let bin = fake(t.path(), &script);
        unsafe { std::env::set_var("OMNI_BIN", &bin) };
        let dir = t.path();
        let env = BTreeMap::new();
        // the newest session of another project is never this task's session, also without a
        // known start time
        let newest = newest_session("claude", &env, dir, None).unwrap().unwrap();
        assert_eq!(newest.0, "claude:s1");
        assert!(
            newest_session("claude", &env, dir, Some(1.0))
                .unwrap()
                .is_some()
        );
        assert!(
            newest_session("claude", &env, dir, Some(2_000_000_000.0))
                .unwrap()
                .is_none()
        );
        let bundle = dir.join("b.json");
        export("claude:s1", &env, dir, &bundle).unwrap();
        assert!(bundle.is_file());
        let imported = import_bundle(&bundle, &env, dir).unwrap();
        assert!(imported.starts_with("imported:"));
        let target = dir.join("home");
        let ref_ = materialize(&imported, "claude", &target, dir).unwrap();
        assert_eq!(ref_, "claude:s2");
        unsafe { std::env::remove_var("OMNI_BIN") };
    }
}
