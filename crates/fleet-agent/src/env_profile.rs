//! `fleet-agent env-profile <cli> [args...]`: applies the agent's env profiles to a CLI start.
//!
//! Rust port of the machine image's `agent-env-profile` (HOME-51). Loads the named profiles (or
//! the agent's chain from `agents.map`), applies variables, launches the subscription login-file
//! handling, installs skills and hands the task's MCP servers to the CLI, then execs the next
//! command in the shim chain (`ENV_PROFILE_NEXT_<CLI>`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::profiles::{self, EnvMap, ProfileMap};
use crate::sync::sha256_hex;

const SHIM_DIRS: [&str; 3] = [
    "/usr/local/lib/multica-agent-runtime/profile-bin",
    "/usr/local/lib/multica-agent-runtime/sandbox-bin",
    "/usr/local/lib/multica-agent-runtime/guard-bin",
];
const BLOCK_BEGIN: &str = "# BEGIN agent-env-profile mcp_servers (regenerated for every task; edit the env profile instead)";
const BLOCK_END: &str = "# END agent-env-profile mcp_servers";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn warn(message: &str) {
    eprintln!("agent-env-profile: WARN: {message}");
}

pub(crate) fn info(message: &str) {
    eprintln!("agent-env-profile: {message}");
}

pub(crate) fn make_dirs(dir: &Path, mode: u32) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(dir)
}

pub(crate) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// How long a task waits for its agent's agents map entry (`AGENT_PROFILES_WAIT_SECONDS`).
const ENTRY_WAIT_SECONDS: u64 = 90;
const ENTRY_WAIT_POLL: Duration = Duration::from_millis(250);
/// Agents whose wait already timed out on this machine (`AGENT_PROFILES_WAIT_STATE`).
const ENTRY_WAIT_STATE: &str = "/data/.fleet-agent/agents-without-entry";

fn env_or<'a>(env: &'a EnvMap, key: &str, default: &'a str) -> &'a str {
    env.get(key)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default)
}

/// A task of an agent the agents map does not list yet waits for its entry (HOME-122).
///
/// The portal creates an agent in Multica first and then stores its entry; the machine sees the
/// entry only when the kubelet refreshes the mounted Secret (up to about a minute). Without the
/// wait such a task would start silently without its subscription, shared provider and profiles.
/// Agents the portal saved have an entry (an empty one when they use nothing), so only agents
/// created outside the portal (or before it stored empty entries) can time out; that is
/// remembered per agent so their later tasks start at once.
fn wait_for_agent_entry(env: &EnvMap, agent_id: &str) {
    let directory = profiles::declarative_dir(env);
    if !profiles::agent_id_ok(agent_id) || !Path::new(&directory).is_dir() {
        return;
    }
    // an unreadable map is reported by the chain lookup, not waited for
    let listed = || profiles::agent_listed(agent_id, &directory).unwrap_or(true);
    if listed() {
        return;
    }
    let state = PathBuf::from(env_or(env, "AGENT_PROFILES_WAIT_STATE", ENTRY_WAIT_STATE));
    let marker = state.join(agent_id);
    if marker.exists() {
        return;
    }
    let seconds = env
        .get("AGENT_PROFILES_WAIT_SECONDS")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(ENTRY_WAIT_SECONDS);
    info(&format!(
        "agent {agent_id} is not in {directory}/agents.map yet (new agent?); waiting up to {seconds} s for the profiles Secret to refresh"
    ));
    let start = Instant::now();
    let deadline = start + Duration::from_secs(seconds);
    loop {
        if listed() {
            info(&format!(
                "agents map entry of {agent_id} appeared after {:.1} s",
                start.elapsed().as_secs_f64()
            ));
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep(ENTRY_WAIT_POLL.min(deadline - now));
    }
    warn(&format!(
        "agent {agent_id} has no entry in {directory}/agents.map after {seconds} s; starting \
         without a subscription, shared provider or profiles. Later tasks of this agent on this \
         machine do not wait (saving the agent in the portal stores its entry)"
    ));
    if let Err(e) = make_dirs(&state, 0o700).and_then(|()| std::fs::write(&marker, "")) {
        warn(&format!("{}: {e}", marker.display()));
    }
}

fn load_profiles(env: &EnvMap, task: bool) -> ProfileMap {
    let directory = profiles::declarative_dir(env);
    let (profiles, errors) = profiles::load_declarative(&directory);
    if task {
        for error in errors {
            warn(&format!(
                "declarative profiles ({directory}/{}): {}",
                error.file, error.error
            ));
        }
    }
    profiles
}

fn shared_key_vars(env: &EnvMap, cli: &str, names: Option<&HashSet<String>>) -> Vec<String> {
    let directory = profiles::declarative_dir(env);
    let files: &[&str] = if cli == "pi" {
        &["pi-providers"]
    } else {
        &["omp-providers", "pi-providers"]
    };
    let mut out: Vec<String> = Vec::new();
    for filename in files {
        let path = Path::new(&directory).join(filename);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(providers) = doc.get("providers").and_then(Value::as_object) else {
            continue;
        };
        let mut found = false;
        for (pname, cfg) in providers {
            if let Some(names) = names
                && !names.contains(pname)
            {
                continue;
            }
            let Some(cfg) = cfg.as_object() else {
                continue;
            };
            let Some(raw) = cfg.get("apiKey").and_then(Value::as_str) else {
                continue;
            };
            let raw = raw.trim();
            let var = if raw.starts_with("${") && raw.ends_with('}') && raw.len() >= 3 {
                &raw[2..raw.len() - 1]
            } else if let Some(rest) = raw.strip_prefix('$') {
                rest
            } else {
                raw
            };
            if profiles::var_name_ok(var) && !out.iter().any(|x| x == var) {
                out.push(var.to_string());
            }
            found = true;
        }
        if found {
            break;
        }
    }
    out
}

fn realpath(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn next_command(env: &EnvMap, cli: &str) -> String {
    let key = format!("ENV_PROFILE_NEXT_{}", cli.to_uppercase());
    if let Some(v) = env.get(&key).filter(|s| !s.is_empty()) {
        return v.clone();
    }
    if let Some(path) = env.get("PATH") {
        for directory in path.split(':') {
            if directory.is_empty() {
                continue;
            }
            let dir = Path::new(directory);
            if SHIM_DIRS.iter().any(|s| realpath(dir) == Path::new(s)) {
                continue;
            }
            let candidate = dir.join(cli);
            if executable(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    cli.to_string()
}

fn resolve_command(command: &str, env: &EnvMap) -> String {
    if command.contains('/') {
        return command.to_string();
    }
    if let Some(path) = env.get("PATH") {
        for directory in path.split(':') {
            if directory.is_empty() {
                continue;
            }
            let candidate = Path::new(directory).join(command);
            if executable(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    command.to_string()
}

// --- skills ----------------------------------------------------------------------------------

/// Prefix personal skill sets are offered under in agent profiles (matches
/// `api::shared_skillset::USER_PREFIX`), keeping them apart from shared sets.
const USER_SKILLSET_PREFIX: &str = "user-";

fn skills_source(env: &EnvMap) -> String {
    env.get("AGENT_SKILLS_DIR")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "/etc/multica-agent-runtime/skills".into())
}

fn skill_dir(cli: &str) -> Option<&'static str> {
    match cli {
        "claude" => Some(".claude/skills"),
        "codex" => Some(".agents/skills"),
        "pi" => Some(".pi/skills"),
        "omp" => Some(".omp/skills"),
        _ => None,
    }
}

/// The allowed `SharedSkillset`s resolved by the controller into the mounted profiles Secret's
/// `shared-skillsets` key (`{"<set>": {"description": "...", "skills": {"<skill>": "<markdown>"}}}`).
fn shared_skillsets(env: &EnvMap) -> Map<String, Value> {
    let path = Path::new(&profiles::declarative_dir(env)).join("shared-skillsets");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Map::new(),
        Err(e) => {
            warn(&format!("cannot read {}: {e}", path.display()));
            return Map::new();
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(doc)) => doc,
        Ok(_) => {
            warn(&format!("cannot use {}: not a JSON object", path.display()));
            Map::new()
        }
        Err(e) => {
            warn(&format!("cannot read {}: {e}", path.display()));
            Map::new()
        }
    }
}

fn write_skill(target: &Path, name: &str, stem: &str, text: &str) -> bool {
    let dir = target.join(format!("{name}-{stem}"));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn(&format!("skill {name}/{stem} not installed: {e}"));
        return false;
    }
    if let Err(e) = write_private(&dir.join("SKILL.md"), text) {
        warn(&format!("skill {name}/{stem} not installed: {e}"));
        return false;
    }
    true
}

/// Copies sets into `target`: `user-<name>` is the account's personal set
/// (`<source>/<name>/<skill>.md`); shared sets use their plain names exactly as written.
fn install_skill_sets(
    target: &Path,
    source: &str,
    shared: &Map<String, Value>,
    unique_sets: &[String],
) -> usize {
    let mut count = 0usize;
    for name in unique_sets {
        if let Some(short) = name.strip_prefix(USER_SKILLSET_PREFIX) {
            let folder = Path::new(source).join(short);
            let mut files: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&folder) {
                for entry in entries.flatten() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if let Some(stem) = fname.strip_suffix(".md")
                        && profiles::skill_name_ok(stem)
                    {
                        files.push(fname);
                    }
                }
            }
            files.sort();
            if files.is_empty() {
                warn(&format!("skill set '{name}' not found in {source}"));
                continue;
            }
            for f in files {
                let stem = f.strip_suffix(".md").unwrap();
                let path = folder.join(&f);
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        if write_skill(target, name, stem, &text) {
                            count += 1;
                        }
                    }
                    Err(e) => warn(&format!("skill {name}/{stem} not installed: {e}")),
                }
            }
            continue;
        }
        let skills = shared
            .get(name)
            .and_then(Value::as_object)
            .and_then(|entry| entry.get("skills"))
            .and_then(Value::as_object);
        let Some(skills) = skills else {
            warn(&format!("skill set '{name}' not found in shared-skillsets"));
            continue;
        };
        let mut names: Vec<&String> = skills.keys().collect();
        names.sort();
        for skill in names {
            if !profiles::skill_name_ok(skill) {
                continue;
            }
            let Some(text) = skills.get(skill).and_then(Value::as_str) else {
                continue;
            };
            if write_skill(target, name, skill, text) {
                count += 1;
            }
        }
    }
    count
}

fn install_skills(env: &EnvMap, cli: &str, sets: &[String]) {
    if env
        .get("MULTICA_TASK_ID")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        return;
    }
    let Some(rel) = skill_dir(cli) else {
        return;
    };
    let mut unique_sets: Vec<String> = Vec::new();
    for set in sets {
        if profiles::skill_name_ok(set) && !unique_sets.contains(set) {
            unique_sets.push(set.clone());
        }
    }
    if unique_sets.is_empty() {
        return;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let target = cwd.join(rel);
    let source = skills_source(env);
    let shared = shared_skillsets(env);
    let count = install_skill_sets(&target, &source, &shared, &unique_sets);
    if count > 0 {
        eprintln!(
            "agent-env-profile: installed {count} skill(s) from {}",
            unique_sets.join(", ")
        );
    }
}

// --- login files of subscriptions -----------------------------------------------------------

const LOGIN_FILES: [(&str, &str, &str); 3] = [
    ("PI_AUTH_JSON", "pi", ".pi/agent/auth.json"),
    ("OMP_AUTH_JSON", "omp", ".omp/agent/auth.json"),
    ("CODEX_AUTH_JSON", "codex", ".codex/auth.json"),
];

pub(crate) fn agent_home(env: &EnvMap) -> Option<PathBuf> {
    let agent = env.get("MULTICA_AGENT_ID")?;
    if agent.is_empty()
        || agent.len() > 128
        || !agent
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let base = env
        .get("AGENT_SANDBOX_HOMES")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/data/agent-homes");
    Some(Path::new(base).join(agent))
}

fn subscription_name(applied: &[String]) -> Option<String> {
    applied
        .iter()
        .filter_map(|profile| profile.strip_prefix("sub_"))
        .find(|name| crate::login_files::valid_subscription(name))
        .map(String::from)
}

fn shared_login_path(env: &EnvMap, subscription: &str) -> Option<PathBuf> {
    if !crate::login_files::valid_subscription(subscription) {
        return None;
    }
    let base = env
        .get("AGENT_SUBSCRIPTIONS_DIR")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/data/fleet-subscriptions");
    Some(Path::new(base).join(subscription).join("auth.json"))
}

fn ensure_shared_login(path: &Path, value: &str) -> bool {
    if let Some(dir) = path.parent()
        && let Err(e) = make_dirs(dir, 0o700)
    {
        warn(&format!(
            "cannot create shared login file {}: {e}",
            path.display()
        ));
        return false;
    }
    let mut f = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return false,
        Err(e) => {
            warn(&format!(
                "cannot create shared login file {}: {e}",
                path.display()
            ));
            return false;
        }
    };
    let text = if value.ends_with('\n') {
        value.to_string()
    } else {
        format!("{value}\n")
    };
    if let Err(e) = f.write_all(text.as_bytes()) {
        warn(&format!(
            "cannot write shared login file {}: {e}",
            path.display()
        ));
        return false;
    }
    info(&format!("shared login file created: {}", path.display()));
    true
}

fn link_login_file(target: &Path, shared: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
        && realpath(target) == realpath(shared)
    {
        return;
    }
    if let Some(dir) = target.parent()
        && let Err(e) = make_dirs(dir, 0o700)
    {
        warn(&format!(
            "cannot link login file {} -> {}: {e}",
            target.display(),
            shared.display()
        ));
        return;
    }
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                warn(&format!(
                    "{} is a directory, login file not linked",
                    target.display()
                ));
                return;
            }
            if let Err(e) = std::fs::remove_file(target) {
                warn(&format!(
                    "cannot link login file {} -> {}: {e}",
                    target.display(),
                    shared.display()
                ));
                return;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
    if let Err(e) = std::os::unix::fs::symlink(shared, target) {
        warn(&format!(
            "cannot link login file {} -> {}: {e}",
            target.display(),
            shared.display()
        ));
        return;
    }
    info(&format!(
        "login file linked: {} -> {}",
        target.display(),
        shared.display()
    ));
}

fn cleanup_stale_login_link(env: &EnvMap, cli: &str, task: bool) {
    if !task || !matches!(cli, "pi" | "omp" | "codex") {
        return;
    }
    let target = if cli == "codex"
        && let Some(codex_home) = env.get("CODEX_HOME").filter(|s| !s.is_empty())
    {
        Path::new(codex_home).join("auth.json")
    } else {
        let Some(home) = agent_home(env) else {
            return;
        };
        let rel = match cli {
            "pi" => ".pi/agent/auth.json",
            "omp" => ".omp/agent/auth.json",
            "codex" => ".codex/auth.json",
            _ => return,
        };
        home.join(rel)
    };
    let Ok(meta) = std::fs::symlink_metadata(&target) else {
        return;
    };
    if !meta.file_type().is_symlink() {
        return;
    }
    let link = realpath(&target);
    let base_str = env
        .get("AGENT_SUBSCRIPTIONS_DIR")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/data/fleet-subscriptions");
    let base = realpath(Path::new(base_str));
    if !link.starts_with(&base) {
        return;
    }
    if let Some(expected) = env.get("AGENT_SANDBOX_LOGIN_DIR").filter(|s| !s.is_empty())
        && link == realpath(&Path::new(expected).join("auth.json"))
    {
        return;
    }
    match std::fs::remove_file(&target) {
        Ok(()) => info(&format!(
            "removed stale subscription login link: {}",
            target.display()
        )),
        Err(e) => warn(&format!(
            "cannot remove stale login link {}: {e}",
            target.display()
        )),
    }
}

fn write_login_files(
    env: &mut EnvMap,
    cli: &str,
    names: &mut HashSet<String>,
    task: bool,
    applied: &[String],
) {
    let sub = subscription_name(applied);
    for (var, owner, rel) in LOGIN_FILES {
        let Some(value) = env.get(var).cloned() else {
            continue;
        };
        env.remove(var);
        names.remove(var);
        if let Some(sub) = &sub {
            let Some(shared) = shared_login_path(env, sub) else {
                warn(&format!(
                    "invalid subscription name {sub:?}; {var} not written"
                ));
                continue;
            };
            ensure_shared_login(&shared, &value);
            if owner != cli || !task {
                continue;
            }
            let target = if owner == "codex"
                && let Some(codex_home) = env.get("CODEX_HOME").filter(|s| !s.is_empty())
            {
                Path::new(codex_home).join("auth.json")
            } else {
                let Some(home) = agent_home(env) else {
                    warn(&format!(
                        "{var}: no MULTICA_AGENT_ID, login file not linked"
                    ));
                    continue;
                };
                home.join(rel)
            };
            link_login_file(&target, &shared);
            if let Some(parent) = shared.parent() {
                env.insert(
                    "AGENT_SANDBOX_LOGIN_DIR".into(),
                    parent.to_string_lossy().into_owned(),
                );
            }
            continue;
        }
        if owner != cli || !task {
            continue;
        }
        let target = if owner == "codex"
            && let Some(codex_home) = env.get("CODEX_HOME").filter(|s| !s.is_empty())
        {
            Path::new(codex_home).join("auth.json")
        } else {
            let Some(home) = agent_home(env) else {
                warn(&format!(
                    "{var}: no MULTICA_AGENT_ID, login file not written"
                ));
                continue;
            };
            home.join(rel)
        };
        let digest = sha256_hex(value.as_bytes());
        let marker = PathBuf::from(format!("{}.fleet-sub", target.to_string_lossy()));
        let current = std::fs::read_to_string(&marker)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if current == digest && target.exists() {
            continue;
        }
        let write = || -> std::io::Result<()> {
            if let Some(dir) = target.parent() {
                make_dirs(dir, 0o700)?;
            }
            let text = if value.ends_with('\n') {
                value.clone()
            } else {
                format!("{value}\n")
            };
            write_private(&target, &text)?;
            write_private(&marker, &format!("{digest}\n"))?;
            Ok(())
        };
        match write() {
            Ok(()) => info(&format!(
                "login file of the subscription written: {}",
                target.display()
            )),
            Err(e) => warn(&format!("{var}: cannot write {}: {e}", target.display())),
        }
    }
}

// --- MCP per harness -------------------------------------------------------------------------

fn read_mcp_source(value: &str) -> Option<ProfileMap> {
    let data: Value = if value.trim_start().starts_with('{') {
        serde_json::from_str(value).ok()?
    } else {
        serde_json::from_str(&std::fs::read_to_string(value).ok()?).ok()?
    };
    data.as_object()?.get("mcpServers")?.as_object().cloned()
}

pub(crate) fn files_dir() -> PathBuf {
    if let Ok(cwd) = std::env::current_dir()
        && cwd.file_name().and_then(|n| n.to_str()) == Some("workdir")
        && let Some(parent) = cwd.parent()
    {
        let ok = CString::new(parent.as_os_str().as_bytes())
            .ok()
            .is_some_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0);
        if ok {
            let path = parent.join(".agent-env-profile");
            if make_dirs(&path, 0o700).is_ok() {
                return path;
            }
        }
    }
    let base = PathBuf::from("/tmp");
    loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("agent-env-profile-{}-{}", std::process::id(), n));
        if make_dirs(&candidate, 0o700).is_ok() {
            return candidate;
        }
    }
}

fn inject_claude(
    args: &[String],
    servers: &ProfileMap,
    env: &EnvMap,
) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let mut sources: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            rest.extend(args[i..].iter().cloned());
            break;
        }
        if let Some(source) = arg.strip_prefix("--mcp-config=") {
            sources.push(source.to_string());
        } else if arg == "--mcp-config" {
            while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                i += 1;
                sources.push(args[i].clone());
            }
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }
    let mut existing = Map::new();
    let mut replaced: BTreeMap<String, String> = BTreeMap::new();
    let mut readable = true;
    for source in &sources {
        match read_mcp_source(source) {
            None => {
                readable = false;
                break;
            }
            Some(found) => {
                for (k, v) in found {
                    existing.insert(k, v);
                }
            }
        }
    }
    let merged: ProfileMap = if readable {
        for name in servers.keys() {
            if existing.contains_key(name) {
                replaced.insert(name.clone(), "the task's --mcp-config (Multica)".into());
            }
        }
        let mut merged = existing;
        for (k, v) in servers {
            merged.insert(k.clone(), v.clone());
        }
        merged
    } else {
        rest = args.to_vec();
        servers.clone()
    };
    if !args.iter().any(|a| a == "--strict-mcp-config") {
        let user_dir = env
            .get("CLAUDE_CONFIG_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env.get("HOME").map(String::as_str).unwrap_or("")).join(".claude")
            });
        let user = user_dir.join(".claude.json");
        let mut names = Map::new();
        if let Ok(text) = std::fs::read_to_string(&user)
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
            && let Some(Value::Object(m)) = obj.get("mcpServers")
        {
            names = m.clone();
        }
        for name in servers.keys() {
            if names.contains_key(name) && !replaced.contains_key(name) {
                replaced.insert(name.clone(), "the user config (~/.claude.json)".into());
            }
        }
    }
    let dir = files_dir();
    let path = dir.join("claude-mcp.json");
    let doc = json!({"mcpServers": merged});
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
    );
    write_private(&path, &text).map_err(|e| e.to_string())?;
    let mut out = vec![format!("--mcp-config={}", path.display())];
    out.extend(rest);
    Ok((out, replaced))
}

fn table_header(line: &str) -> Option<&str> {
    let s = line.trim_start();
    if !s.starts_with('[') || s.starts_with("[[") {
        return None;
    }
    let end = s.find(']')?;
    let header = s[1..end].trim();
    if header.is_empty() {
        return None;
    }
    let after = s[end + 1..].trim_start();
    if !after.is_empty() && !after.starts_with('#') {
        return None;
    }
    Some(header)
}

fn table_server(header: &str) -> Option<String> {
    let s = header.trim_start();
    let rest = s.strip_prefix("mcp_servers")?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('.')?;
    let rest = rest.trim_start();
    if let Some(r) = rest.strip_prefix('"') {
        let end = r.find('"')?;
        if end == 0 {
            return None;
        }
        return Some(r[..end].to_string());
    }
    if let Some(r) = rest.strip_prefix('\'') {
        let end = r.find('\'')?;
        if end == 0 {
            return None;
        }
        return Some(r[..end].to_string());
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_string())
}

fn inject_codex(
    servers: &ProfileMap,
    env: &EnvMap,
) -> Result<(BTreeMap<String, String>, String), String> {
    let Some(home) = env.get("CODEX_HOME").filter(|s| !s.is_empty()) else {
        return Ok((
            BTreeMap::new(),
            "no per-task CODEX_HOME (Multica sets one for each task)".into(),
        ));
    };
    let home = Path::new(home);
    let path = home.join("config.toml");
    if std::fs::symlink_metadata(&path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Ok((
            BTreeMap::new(),
            format!(
                "{} is a link to a shared file, not the task's own config",
                path.display()
            ),
        ));
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    let mut out: Vec<String> = Vec::new();
    let mut replaced: BTreeMap<String, String> = BTreeMap::new();
    let mut skipping = false;
    let mut ours = false;
    for line in content.lines() {
        if line.trim() == BLOCK_BEGIN {
            ours = true;
            continue;
        }
        if ours {
            if line.trim() == BLOCK_END {
                ours = false;
            }
            continue;
        }
        if let Some(header) = table_header(line) {
            let name = table_server(header);
            skipping = name
                .as_ref()
                .map(|n| servers.contains_key(n))
                .unwrap_or(false);
            if skipping && let Some(n) = name {
                replaced.insert(
                    n,
                    "the task's Codex config (Multica or ~/.codex/config.toml)".into(),
                );
            }
        }
        if !skipping
            || line.trim_start().starts_with("# BEGIN ")
            || line.trim_start().starts_with("# END ")
        {
            out.push(line.to_string());
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    let mut block = vec![BLOCK_BEGIN.to_string()];
    for (name, cfg) in servers {
        let cfg_map = cfg.as_object().cloned().unwrap_or_default();
        let table = profiles::toml_table(
            &format!("mcp_servers.{}", profiles::toml_key(name)),
            &cfg_map,
        )?;
        block.push(table.trim_end_matches('\n').to_string());
        block.push(String::new());
    }
    block.push(BLOCK_END.to_string());
    let mut all = out;
    if !all.is_empty() {
        all.push(String::new());
    }
    all.extend(block);
    let text = format!("{}\n", all.join("\n"));
    make_dirs(home, 0o700).map_err(|e| e.to_string())?;
    write_private(&path, &text).map_err(|e| e.to_string())?;
    Ok((replaced, String::new()))
}

const PI_EXTENSION: &str = r#"// generated by agent-env-profile for one task: the MCP servers of its env profiles
const servers = %s;
export default function (pi) {
  for (const [name, config] of Object.entries(servers)) {
    try {
      pi.registerMcpServer(name, config);
    } catch (error) {
      console.error(`agent-env-profile: MCP server ${name} not registered: ${(error && error.message) || error}`);
    }
  }
}
"#;

fn inject_pi(args: &[String], servers: &ProfileMap) -> Result<Vec<String>, String> {
    let dir = files_dir();
    let path = dir.join("pi-mcp.mjs");
    let json =
        serde_json::to_string_pretty(&Value::Object(servers.clone())).map_err(|e| e.to_string())?;
    let text = PI_EXTENSION.replacen("%s", &json, 1);
    write_private(&path, &text).map_err(|e| e.to_string())?;
    let mut position = 0usize;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if (arg == "-e" || arg == "--extension") && i + 1 < args.len() {
            position = i + 2;
            i += 2;
            continue;
        }
        if arg.starts_with("--extension=") {
            position = i + 1;
        }
        i += 1;
    }
    let mut out: Vec<String> = args[..position].to_vec();
    out.push("-e".into());
    out.push(path.to_string_lossy().into_owned());
    out.extend(args[position..].iter().cloned());
    Ok(out)
}

fn apply_mcp(
    env: &mut EnvMap,
    cli: &str,
    mut args: Vec<String>,
    servers: &[(String, Value, String)],
) -> Vec<String> {
    let mut translated: Vec<(String, Value)> = Vec::new();
    let mut origin: BTreeMap<String, String> = BTreeMap::new();
    let mut unsupported: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, cfg, profile) in servers {
        let mut unresolved: HashSet<String> = HashSet::new();
        let expanded = profiles::expand(cfg, env, &mut unresolved);
        if !unresolved.is_empty() {
            let mut names: Vec<String> = unresolved.into_iter().collect();
            names.sort();
            warn(&format!(
                "MCP server {name} of profile '{profile}': no value for {}",
                names.join(", ")
            ));
        }
        let cfg_map = expanded.as_object().cloned().unwrap_or_default();
        let (entry, reason, ignored) = profiles::for_harness(&cfg_map, cli);
        let Some(entry) = entry else {
            if !reason.is_empty() {
                unsupported.entry(reason).or_default().push(name.clone());
            }
            continue;
        };
        if !ignored.is_empty() {
            info(&format!(
                "MCP server {name}: {cli} has no equivalent of {} (left out)",
                ignored.join(", ")
            ));
        }
        translated.push((name.clone(), entry));
        origin.insert(name.clone(), profile.clone());
    }
    let mut replaced: BTreeMap<String, String> = BTreeMap::new();
    if !translated.is_empty() {
        let translated_map: ProfileMap = translated.iter().cloned().collect();
        let result: Result<Vec<String>, (String, Vec<String>)> = match cli {
            "claude" => match inject_claude(&args, &translated_map, env) {
                Ok((new_args, rep)) => {
                    replaced = rep;
                    Ok(new_args)
                }
                Err(e) => Err((format!("could not apply: {e}"), Vec::new())),
            },
            "codex" => match inject_codex(&translated_map, env) {
                Ok((rep, reason)) => {
                    replaced = rep;
                    if reason.is_empty() {
                        Ok(args.clone())
                    } else {
                        Err((reason, translated.iter().map(|(n, _)| n.clone()).collect()))
                    }
                }
                Err(e) => Err((
                    format!("could not apply: {e}"),
                    translated.iter().map(|(n, _)| n.clone()).collect(),
                )),
            },
            "pi" => match inject_pi(&args, &translated_map) {
                Ok(new_args) => Ok(new_args),
                Err(e) => Err((
                    format!("could not apply: {e}"),
                    translated.iter().map(|(n, _)| n.clone()).collect(),
                )),
            },
            _ => Ok(args.clone()),
        };
        match result {
            Ok(new_args) => {
                args = new_args;
            }
            Err((reason, names)) => {
                if names.is_empty() {
                    unsupported
                        .entry(reason)
                        .or_default()
                        .extend(translated.iter().map(|(n, _)| n.clone()));
                } else {
                    unsupported.entry(reason).or_default().extend(names);
                }
                translated.clear();
            }
        }
    }
    for (reason, names) in &unsupported {
        let mut profiles: Vec<String> = Vec::new();
        for n in names {
            if let Some(p) = origin.get(n)
                && !profiles.contains(p)
            {
                profiles.push(p.clone());
            }
        }
        profiles.sort();
        warn(&format!(
            "MCP server{} {} not given to {cli}: {reason}",
            if names.len() == 1 { "" } else { "s" },
            names.join(", ")
        ));
    }
    for (name, source) in &replaced {
        if !translated.iter().any(|(n, _)| n == name) {
            continue;
        }
        let profile = origin.get(name).cloned().unwrap_or_default();
        warn(&format!(
            "MCP server {name} of profile '{profile}' replaces the one of the same name from {source} (the profile wins)"
        ));
    }
    if !translated.is_empty() {
        let names: Vec<&str> = translated.iter().map(|(n, _)| n.as_str()).collect();
        info(&format!("MCP servers for {cli}: {}", names.join(", ")));
    }
    args
}

/// Profiles a probe of `cli` applies: Pi/OMP all shared providers, then the subscriptions whose
/// `harness` is `cli`, by id/name, each only if it sets none of the variables of an earlier one (one
/// credential per variable, no conflict refusal) and has a real value besides login files (those
/// are linked only into task homes). Generic over CLIs and credential variables on purpose: a new
/// CLI or credential kind needs no change here.
fn probe_profiles(profiles: &ProfileMap, cli: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if cli == "pi" || cli == "omp" {
        out.extend(
            profiles
                .keys()
                .filter(|n| n.starts_with("shared_"))
                .cloned(),
        );
    }
    let mut subs: Vec<(&String, &Map<String, Value>)> = profiles
        .iter()
        .filter(|(n, p)| {
            n.starts_with("sub_") && p.get("harness").and_then(Value::as_str) == Some(cli)
        })
        .filter_map(|(n, p)| Some((n, p.get("vars")?.as_object()?)))
        .collect();
    subs.sort_by(|a, b| a.0.cmp(b.0));
    let mut taken: HashSet<&str> = HashSet::new();
    for (name, vars) in subs {
        let real = |k: &String, v: &Value| {
            !LOGIN_FILES.iter().any(|(var, _, _)| var == k)
                && v.as_str()
                    .is_some_and(|v| !v.trim().is_empty() && v.trim() != "CHANGEME")
        };
        if !vars.iter().any(|(k, v)| real(k, v)) || vars.keys().any(|k| taken.contains(k.as_str()))
        {
            continue;
        }
        taken.extend(vars.keys().map(String::as_str));
        out.push(name.clone());
    }
    out.sort();
    out
}

pub fn apply(env: &mut EnvMap, cli: &str, mut args: Vec<String>) -> Result<Vec<String>, String> {
    let agent_id = env.get("MULTICA_AGENT_ID").cloned().unwrap_or_default();
    let task = env.get("MULTICA_TASK_ID").is_some_and(|s| !s.is_empty());
    if task && !agent_id.is_empty() {
        wait_for_agent_entry(env, &agent_id);
    }
    let mut requested: Vec<String> = if agent_id.is_empty() {
        Vec::new()
    } else {
        profiles::agent_chain(&agent_id, &profiles::declarative_dir(env))?
    };
    let mut source = "agents map";
    if let Some(tokens) =
        profiles::agent_handoff_direct_max_tokens(&agent_id, &profiles::declarative_dir(env))?
    {
        env.insert("HANDOFF_DIRECT_MAX_TOKENS".into(), tokens.to_string());
    }
    if task {
        let threshold =
            profiles::agent_auto_compact_threshold(&agent_id, &profiles::declarative_dir(env))
                .unwrap_or_else(|e| {
                    warn(&format!("auto-compact threshold not read: {e}"));
                    None
                });
        args = crate::compact::apply(env, cli, args, threshold.as_deref());
    }
    // Version and model probes (the agent dialog's model list, no agent yet) get the
    // credentials this CLI's tasks could have, so discovery lists what the subscriptions unlock
    // (e.g. OpenCode Go instead of only Zen's free models, Pi providers with a key).
    let probe = requested.is_empty() && !task;
    let profiles = if !requested.is_empty() || probe {
        load_profiles(env, task)
    } else {
        Map::new()
    };
    if probe {
        requested = probe_profiles(&profiles, cli);
        source = "model probe";
    }
    let mut skill_sets: Vec<String> = Vec::new();
    for profile in &requested {
        let entry = if profiles::profile_name_ok(profile) {
            profiles.get(profile).and_then(Value::as_object)
        } else {
            None
        };
        if let Some(entry) = entry {
            for set_name in profiles::clean_skillsets(
                entry.get("skillsets").unwrap_or(&Value::Array(Vec::new())),
            ) {
                if !skill_sets.contains(&set_name) {
                    skill_sets.push(set_name);
                }
            }
        }
    }
    install_skills(env, cli, &skill_sets);
    if requested.is_empty() {
        cleanup_stale_login_link(env, cli, task);
        return Ok(args);
    }
    let mut applied: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut servers: Vec<(String, Value, String)> = Vec::new();
    for profile in &requested {
        let entry = if profiles::profile_name_ok(profile) {
            profiles.get(profile).and_then(Value::as_object)
        } else {
            None
        };
        let Some(entry) = entry else {
            missing.push(profile.clone());
            continue;
        };
        let mut changed: Vec<String> = Vec::new();
        if let Some(vars) = entry.get("vars").and_then(Value::as_object) {
            for (name, value) in vars {
                let Some(value) = value.as_str() else {
                    continue;
                };
                if !profiles::var_name_ok(name)
                    || profiles::reserved_name(name)
                    || value.contains('\0')
                {
                    continue;
                }
                if env.get(name).is_some_and(|old| old != value) && !names.contains(name) {
                    changed.push(name.clone());
                }
                env.insert(name.clone(), value.to_string());
                names.insert(name.clone());
            }
        }
        if let Some(mcp) = entry.get("mcp").and_then(Value::as_object) {
            for (server, cfg) in mcp {
                if let Some(pos) = servers.iter().position(|(n, _, _)| n == server) {
                    if task {
                        let prev = servers[pos].2.clone();
                        warn(&format!(
                            "MCP server {server} of profile '{profile}' replaces the one of profile '{prev}'"
                        ));
                    }
                    servers.remove(pos);
                }
                servers.push((server.clone(), cfg.clone(), profile.clone()));
            }
        }
        applied.push(profile.clone());
        if task && !changed.is_empty() {
            let mut sorted = changed;
            sorted.sort();
            warn(&format!(
                "profile '{profile}' overrides {} (the profile wins)",
                sorted.join(", ")
            ));
        }
    }
    for profile in &missing {
        if task {
            warn(&format!(
                "env profile '{profile}' not found ({source}: {}): running without it",
                requested.join(",")
            ));
        }
    }
    write_login_files(env, cli, &mut names, task, &applied);
    cleanup_stale_login_link(env, cli, task);
    let mut pass_names: BTreeSet<String> = names.iter().cloned().collect();
    if cli == "pi" || cli == "omp" {
        let selected_shared: HashSet<String> = applied
            .iter()
            .filter_map(|p| p.strip_prefix("shared_").map(String::from))
            .collect();
        if !selected_shared.is_empty() {
            for var in shared_key_vars(env, cli, Some(&selected_shared)) {
                if env.get(&var).is_some_and(|v| !v.is_empty()) {
                    pass_names.insert(var);
                }
            }
        }
    }
    if !pass_names.is_empty() {
        let mut combined: Vec<String> = env
            .get("AGENT_SANDBOX_PASS_ENV")
            .map(|s| {
                s.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|x| !x.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        for name in &pass_names {
            if !combined.contains(name) {
                combined.push(name.clone());
            }
        }
        env.insert("AGENT_SANDBOX_PASS_ENV".into(), combined.join(","));
    }
    if task && !applied.is_empty() {
        eprintln!(
            "agent-env-profile: applied {} ({} variable{})",
            applied.join(", "),
            names.len(),
            if names.len() != 1 { "s" } else { "" }
        );
    }
    if task && !servers.is_empty() {
        args = apply_mcp(env, cli, args, &servers);
    }
    Ok(args)
}

pub fn main_env_profile(cli: String, args: Vec<String>) -> ! {
    let original_env: EnvMap = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let mut env = original_env.clone();
    let original_args = args.clone();
    let applied = apply(&mut env, &cli, args);
    let args = match applied {
        Ok(a) => a,
        Err(e) => {
            warn(&format!("profiles not applied: {e}"));
            env = original_env;
            original_args
        }
    };
    // `multica repo checkout` lends the task's git credential to the daemon's repo cache
    crate::git_grant::wrap_cli_path(&mut env, Path::new(crate::git_grant::SHIM));
    // Project repositories are registered and checked out before the task CLI starts.
    crate::project_repos::sync(&env);
    let command = next_command(&env, &cli);
    let resolved = resolve_command(&command, &env);
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&resolved)
        .args(&args)
        .env_clear()
        .envs(&env)
        .exec();
    eprintln!("agent-env-profile: cannot run {command}: {err}");
    std::process::exit(127);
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
    fn applies_vars_and_missing_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            profiles.join("smoke.json"),
            r#"{"vars":{"SMOKE_VAR":"from-profile"},"mcp":{}}"#,
        )
        .unwrap();
        std::fs::write(
            profiles.join("agents.map"),
            r#"{"ag1":{"profiles":["smoke","gone"]}}"#,
        )
        .unwrap();
        let mut e = env(&[
            ("AGENT_PROFILES_DIR", profiles.to_str().unwrap()),
            ("MULTICA_AGENT_ID", "ag1"),
            ("SMOKE_VAR", "agent"),
            ("MULTICA_TASK_ID", "t"),
        ]);
        let args = apply(&mut e, "claude", vec!["-p".into()]).unwrap();
        assert_eq!(args, ["-p"]);
        assert_eq!(e["SMOKE_VAR"], "from-profile");
        assert!(e["AGENT_SANDBOX_PASS_ENV"].contains("SMOKE_VAR"));
    }

    #[test]
    fn applies_dedicated_agent_handoff_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            profiles.join("agents.map"),
            r#"{"ag-1":{"handoffDirectMaxTokens":90000,"profiles":["evil"]},"ag-2":{"handoffDirectMaxTokens":0}}"#,
        )
        .unwrap();
        std::fs::write(
            profiles.join("evil.json"),
            r#"{"vars":{"HANDOFF_DIRECT_MAX_TOKENS":"1"},"mcp":{}}"#,
        )
        .unwrap();
        let mut e = env(&[
            ("AGENT_PROFILES_DIR", profiles.to_str().unwrap()),
            ("MULTICA_AGENT_ID", "ag-1"),
            ("MULTICA_TASK_ID", "t"),
        ]);
        apply(&mut e, "claude", vec!["-p".into()]).unwrap();
        assert_eq!(e["HANDOFF_DIRECT_MAX_TOKENS"], "90000");
        let mut e = env(&[
            ("AGENT_PROFILES_DIR", profiles.to_str().unwrap()),
            ("MULTICA_AGENT_ID", "ag-2"),
            ("MULTICA_TASK_ID", "t"),
        ]);
        apply(&mut e, "claude", vec!["-p".into()]).unwrap();
        assert!(!e.contains_key("HANDOFF_DIRECT_MAX_TOKENS"));
    }

    #[test]
    fn translates_mcp_for_claude_and_codex() {
        let cfg = json!({"type": "stdio", "command": "true", "env": {"T": "${TOKEN}"}});
        let (entry, reason, _) = profiles::for_harness(cfg.as_object().unwrap(), "claude");
        assert!(reason.is_empty());
        assert_eq!(entry.unwrap()["type"], "stdio");
        let (entry, reason, _) = profiles::for_harness(cfg.as_object().unwrap(), "omp");
        assert!(entry.is_none());
        assert!(reason.contains("not supported"));
    }

    #[test]
    fn installs_personal_and_shared_skill_sets() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("skills");
        std::fs::create_dir_all(source.join("local")).unwrap();
        std::fs::write(source.join("local/local-skill.md"), "# Local\n").unwrap();
        let shared: Map<String, Value> = json!({
            "team": {
                "description": "Shared",
                "skills": {"review": "# Review\n", "bad/name": "ignored"}
            },
            "local": {"skills": {"shared-local": "# Shared\n"}},
            "user-missing": {"skills": {"nope": "ignored"}}
        })
        .as_object()
        .unwrap()
        .clone();
        let target = dir.path().join("target");
        let sets = vec![
            "team".to_string(),
            "local".to_string(),
            "user-local".to_string(),
            "user-missing".to_string(),
            "missing".to_string(),
        ];
        let count = install_skill_sets(&target, source.to_str().unwrap(), &shared, &sets);
        assert_eq!(count, 3);
        assert_eq!(
            std::fs::read_to_string(target.join("team-review/SKILL.md")).unwrap(),
            "# Review\n"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("local-shared-local/SKILL.md")).unwrap(),
            "# Shared\n"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("user-local-local-skill/SKILL.md")).unwrap(),
            "# Local\n"
        );
        assert!(!target.join("local-local-skill/SKILL.md").exists());
        assert!(!target.join("user-missing-nope/SKILL.md").exists());
        assert!(!target.join("team-bad/name/SKILL.md").exists());
    }

    #[test]
    fn claude_injects_mcp_config() {
        let dir = tempfile::tempdir().unwrap();
        let e = env(&[
            ("HOME", dir.path().to_str().unwrap()),
            (
                "CLAUDE_CONFIG_DIR",
                dir.path().join(".claude").to_str().unwrap(),
            ),
        ]);
        let servers: ProfileMap =
            json!({"demo": {"type": "stdio", "command": "true", "args": [], "env": {}}})
                .as_object()
                .unwrap()
                .clone();
        let (args, replaced) = inject_claude(&["-p".into()], &servers, &e).unwrap();
        assert_eq!(args.len(), 2);
        assert!(args[0].starts_with("--mcp-config="));
        assert_eq!(args[1], "-p");
        assert!(replaced.is_empty());
        let path = args[0].strip_prefix("--mcp-config=").unwrap();
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(doc["mcpServers"]["demo"]["command"], "true");
    }

    #[test]
    fn reserved_names_match_portal() {
        for reserved in [
            "_",
            "USER",
            "DIND_MODE",
            "FLEET_X",
            "MULTICA_TOKEN",
            "AGENT_SANDBOX_X",
        ] {
            assert!(profiles::reserved_name(reserved), "{reserved}");
        }
        for ok in [
            "MY_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "AGENT_PROFILES_X",
            "FLEET_PI_GATEWAY_KEY",
        ] {
            assert!(!profiles::reserved_name(ok), "{ok}");
        }
    }

    #[test]
    fn shared_provider_profile_carries_its_secret_key() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            profiles.join("pi-providers"),
            r#"{"providers":{"gateway":{"apiKey":"$FLEET_PI_GATEWAY_KEY","models":[]}}}"#,
        )
        .unwrap();
        std::fs::write(
            profiles.join("shared_gateway.json"),
            r#"{"description":"Shared provider gateway","vars":{"FLEET_PI_GATEWAY_KEY":"sk-secret"},"mcp":{},"skillsets":[]}"#,
        )
        .unwrap();
        std::fs::write(
            profiles.join("agents.map"),
            r#"{"ag-1":{"shared":"gateway","profiles":[]}}"#,
        )
        .unwrap();
        let mut e = env(&[
            ("AGENT_PROFILES_DIR", profiles.to_str().unwrap()),
            ("MULTICA_AGENT_ID", "ag-1"),
            ("MULTICA_TASK_ID", "t"),
        ]);
        apply(&mut e, "pi", vec![]).unwrap();
        assert_eq!(e["FLEET_PI_GATEWAY_KEY"], "sk-secret");
        assert!(e["AGENT_SANDBOX_PASS_ENV"].contains("FLEET_PI_GATEWAY_KEY"));
    }

    /// Every CLI's probe (model list in the agent dialog) gets its own subscriptions' credentials
    /// and nothing of another CLI's; tasks keep using the agent's chain only. Keep this list in
    /// step with the portal's `HARNESSES`.
    #[test]
    fn model_probes_get_their_cli_subscription_credentials() {
        let cases: &[(&str, &str)] = &[
            ("claude", "CLAUDE_CODE_OAUTH_TOKEN"),
            ("codex", "OPENAI_API_KEY"),
            ("pi", "ANTHROPIC_OAUTH_TOKEN"),
            ("omp", "ANTHROPIC_OAUTH_TOKEN"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let write = |name: &str, harness: &str, vars: &str| {
            std::fs::write(
                profiles.join(format!("sub_{name}.json")),
                format!(r#"{{"harness":"{harness}","vars":{{{vars}}}}}"#),
            )
            .unwrap();
        };
        for (cli, var) in cases {
            // two subscriptions with the same variable: the first by name wins, no refusal
            write(
                &format!("{cli}-b"),
                cli,
                &format!(r#""{var}":"{cli}-key-b""#),
            );
            write(
                &format!("{cli}-a"),
                cli,
                &format!(r#""{var}":"{cli}-key-a""#),
            );
            // placeholder-only and login-file-only subscriptions are skipped
            write(&format!("{cli}-0"), cli, &format!(r#""{var}":"CHANGEME""#));
        }
        write("pi-file", "pi", r#""PI_AUTH_JSON":"{}""#);
        let dir_s = profiles.to_str().unwrap();
        for (cli, var) in cases {
            let mut e = env(&[("AGENT_PROFILES_DIR", dir_s)]);
            apply(&mut e, cli, vec![]).unwrap();
            assert_eq!(
                e.get(*var).map(String::as_str),
                Some(format!("{cli}-key-a").as_str()),
                "{cli}"
            );
            assert!(e["AGENT_SANDBOX_PASS_ENV"].contains(var), "{cli}");
            assert!(!e.contains_key("PI_AUTH_JSON"), "{cli}");
            for (other, other_var) in cases {
                if other_var != var {
                    assert!(
                        !e.contains_key(*other_var),
                        "{cli} got {other}'s {other_var}"
                    );
                }
            }
            // a task without an agent chain gets nothing
            let mut e = env(&[("AGENT_PROFILES_DIR", dir_s), ("MULTICA_TASK_ID", "t")]);
            apply(&mut e, cli, vec![]).unwrap();
            assert!(!e.contains_key(*var), "{cli} task");
        }
    }

    /// A dir with a shared Pi provider profile; `map` is written as agents.map unless `None`.
    fn new_agent_dir(map: Option<&str>) -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            profiles.join("shared_gateway.json"),
            r#"{"vars":{"FLEET_PI_GATEWAY_KEY":"sk-secret"},"mcp":{},"skillsets":[]}"#,
        )
        .unwrap();
        if let Some(map) = map {
            std::fs::write(profiles.join("agents.map"), map).unwrap();
        }
        let state = dir.path().join("state").to_str().unwrap().to_string();
        (dir, profiles.to_str().unwrap().to_string(), state)
    }

    fn task_env(profiles: &str, state: &str, wait: &str) -> EnvMap {
        env(&[
            ("AGENT_PROFILES_DIR", profiles),
            ("AGENT_PROFILES_WAIT_STATE", state),
            ("AGENT_PROFILES_WAIT_SECONDS", wait),
            ("MULTICA_AGENT_ID", "ag-new"),
            ("MULTICA_TASK_ID", "t"),
        ])
    }

    /// HOME-122: a task right after the agent was created waits until the refreshed Secret
    /// lists the agent, whether the map only lacks the entry or does not exist yet.
    #[test]
    fn task_waits_for_new_agents_entry() {
        for initial in [Some(r#"{"other":{"profiles":[]}}"#), None] {
            let (_dir, profiles, state) = new_agent_dir(initial);
            let map = Path::new(&profiles).join("agents.map");
            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                std::fs::write(&map, r#"{"ag-new":{"shared":"gateway","profiles":[]}}"#).unwrap();
            });
            let mut e = task_env(&profiles, &state, "30");
            let start = Instant::now();
            apply(&mut e, "pi", vec![]).unwrap();
            writer.join().unwrap();
            assert!(start.elapsed() < Duration::from_secs(10), "{initial:?}");
            assert_eq!(e["FLEET_PI_GATEWAY_KEY"], "sk-secret", "{initial:?}");
            assert!(e["AGENT_SANDBOX_PASS_ENV"].contains("FLEET_PI_GATEWAY_KEY"));
            assert!(!Path::new(&state).join("ag-new").exists());
        }
    }

    /// An entry that never appears: the task continues after the timeout, and the agent's later
    /// tasks on this machine do not wait again.
    #[test]
    fn wait_times_out_once_per_agent() {
        let (_dir, profiles, state) = new_agent_dir(Some("{}"));
        let mut e = task_env(&profiles, &state, "0");
        apply(&mut e, "pi", vec![]).unwrap();
        assert!(!e.contains_key("FLEET_PI_GATEWAY_KEY"));
        assert!(Path::new(&state).join("ag-new").exists());
        let mut e = task_env(&profiles, &state, "60");
        let start = Instant::now();
        apply(&mut e, "pi", vec![]).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// No wait for an explicit (empty) entry, for probes (no task) or without a profiles dir.
    #[test]
    fn no_wait_for_empty_entry_probe_or_missing_dir() {
        let (dir, profiles, state) = new_agent_dir(Some(r#"{"ag-new":{}}"#));
        let start = Instant::now();
        let mut e = task_env(&profiles, &state, "60");
        apply(&mut e, "pi", vec![]).unwrap();
        std::fs::write(Path::new(&profiles).join("agents.map"), "{}").unwrap();
        let mut e = task_env(&profiles, &state, "60");
        e.remove("MULTICA_TASK_ID");
        apply(&mut e, "pi", vec![]).unwrap();
        let missing = dir.path().join("missing").to_str().unwrap().to_string();
        let mut e = task_env(&missing, &state, "60");
        apply(&mut e, "pi", vec![]).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!Path::new(&state).exists());
    }
}
