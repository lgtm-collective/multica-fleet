//! Task-scoped git credentials for the Multica daemon's repo cache (HOME-78).
//!
//! `multica repo checkout` does not clone inside the task: the daemon clones/fetches into its bare
//! repo cache with its own environment, which has no task credential (e.g. a Gitea token from an
//! env profile). Instead of a machine-wide token, the task lends its own credential for exactly the
//! repository being checked out, for as long as that one checkout runs:
//!
//! - `fleet-agent multica-cli [args...]` (task side, `MULTICA_CLI_PATH` and the `multica` PATH
//!   shim): every command except `repo checkout <http(s) url>` is a plain exec of the real CLI.
//!   For a checkout it takes a per-URL lock, opens a grant socket in the task's own directory
//!   (`<grants>/<MULTICA_TASK_ID>/<pid>.sock`), runs the real CLI and removes the socket when the CLI
//!   exits. The socket answers only for the exact URL being checked out, with what
//!   `git credential fill` returns in the task's own environment (no prompts).
//! - `fleet-agent git-credential get` (daemon side, a credential helper in the runner's global git
//!   config with `credential.useHttpPath`): asks every live grant socket. Exactly one socket for the
//!   URL → its answer; none → nothing (git behaves as before); more than one → nothing and a
//!   warning (never guess between two tasks). `store`/`erase` are ignored: nothing is persisted.
//!
//! The per-URL lock (`<locks>/<sha256(url)>.lock`, empty files) keeps at most one grant per URL
//! live, so two agents with different tokens for the same repo never answer the same clone.
//!
//! Environment: `FLEET_GIT_GRANT=off` disables it (plain exec), `FLEET_GIT_GRANT_DIR` /
//! `FLEET_GIT_GRANT_LOCK_DIR` (default `$XDG_RUNTIME_DIR/git-grants` / `.../git-grant-locks`,
//! `XDG_RUNTIME_DIR` default `/run/agent`), `FLEET_GIT_GRANT_LOCK_TIMEOUT` (seconds, default 120),
//! `FLEET_MULTICA_CLI_REAL` (the real CLI, set by `env-profile`).
//!
//! Clone fallback (on by default, `AGENT_GIT_CLONE_FALLBACK=off` in the agent profile disables it):
//! when the daemon refuses a checkout because the runtime owner did not trigger the run, clone it in
//! the task instead (`crate::checkout_fallback`).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::profiles::EnvMap;
use crate::sync::sha256_hex;

/// The `multica` PATH shim; `env-profile` points `MULTICA_CLI_PATH` at it.
pub const SHIM: &str = "/usr/local/lib/multica-agent-runtime/multica-bin/multica";
/// Set in the environment of the wrapper's own `git credential fill`: the daemon-side helper then
/// answers nothing (no recursion when a task shares the runner's git config, sandbox off).
const INNER: &str = "FLEET_GIT_GRANT_INNER";
const MAX_MESSAGE: u64 = 64 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(45);
const FILL_TIMEOUT: Duration = Duration::from_secs(30);

fn disabled(get: &dyn Fn(&str) -> Option<String>) -> bool {
    matches!(
        get("FLEET_GIT_GRANT").as_deref().map(str::trim),
        Some("off" | "0" | "false" | "no")
    )
}

fn runtime_dir(get: &dyn Fn(&str) -> Option<String>, own: &str, leaf: &str) -> PathBuf {
    if let Some(dir) = get(own).filter(|s| !s.trim().is_empty()) {
        return dir.into();
    }
    let base = get("XDG_RUNTIME_DIR")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/run/agent".into());
    Path::new(&base).join(leaf)
}

fn std_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// A remote reduced to what is compared: scheme, host[:port] (lowercase) and the path without
/// leading/trailing slashes and a trailing `.git`. User info, query and fragment are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoKey {
    pub protocol: String,
    pub host: String,
    pub path: String,
}

impl RepoKey {
    fn new(protocol: &str, host: &str, path: &str) -> Option<RepoKey> {
        let protocol = protocol.to_ascii_lowercase();
        if protocol != "https" && protocol != "http" {
            return None;
        }
        let host = host.trim().to_ascii_lowercase();
        let default_port = if protocol == "https" { ":443" } else { ":80" };
        let host = host.strip_suffix(default_port).unwrap_or(&host).to_string();
        let path = path.split(['?', '#']).next().unwrap_or_default();
        let path = path.trim_matches('/');
        let path = path
            .strip_suffix(".git")
            .unwrap_or(path)
            .trim_end_matches('/');
        if host.is_empty() || path.is_empty() {
            return None;
        }
        Some(RepoKey {
            protocol,
            host,
            path: path.to_string(),
        })
    }

    /// `https://user@Host:443/org/repo.git/` → https, host, org/repo.
    pub fn from_url(url: &str) -> Option<RepoKey> {
        let (scheme, rest) = url.trim().split_once("://")?;
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        RepoKey::new(scheme, host, path)
    }

    /// From a git credential request (`protocol`, `host`, `path`; `path` only with useHttpPath).
    pub fn from_request(attrs: &BTreeMap<String, String>) -> Option<RepoKey> {
        RepoKey::new(
            attrs.get("protocol")?,
            attrs.get("host")?,
            attrs.get("path")?,
        )
    }

    fn lock_name(&self) -> String {
        sha256_hex(format!("{}://{}/{}", self.protocol, self.host, self.path).as_bytes())
    }

    fn display(&self) -> String {
        format!("{}://{}/{}", self.protocol, self.host, self.path)
    }
}

/// Parses git's credential format (`key=value` lines, ends at an empty line or EOF).
pub fn parse_attrs(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

fn read_message(stream: &mut impl Read) -> std::io::Result<String> {
    let mut reader = BufReader::new(stream.take(MAX_MESSAGE));
    let mut text = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\n" {
            break;
        }
        text.push_str(&line);
    }
    Ok(text)
}

fn clean(value: &str) -> bool {
    !value.is_empty() && !value.contains(['\n', '\r', '\0'])
}

#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credential({}, <redacted>)", self.username)
    }
}

/// `git credential fill` for `key` in `env` (the task's environment): helpers only, no terminal,
/// no askpass, no GUI; `None` when no helper answers.
pub fn credential_fill(key: &RepoKey, env: &EnvMap) -> Option<Credential> {
    let mut child = Command::new("git")
        .args(["-c", "credential.interactive=false", "credential", "fill"])
        .env_clear()
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("GCM_INTERACTIVE", "never")
        .env(INNER, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let request = format!(
        "protocol={}\nhost={}\npath={}\n\n",
        key.protocol, key.host, key.path
    );
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(request.as_bytes());
    }
    let deadline = Instant::now() + FILL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let attrs = parse_attrs(&String::from_utf8_lossy(&out.stdout));
    let username = attrs.get("username").cloned().unwrap_or_default();
    let password = attrs.get("password").cloned()?;
    if !clean(&password) || (!username.is_empty() && !clean(&username)) {
        return None;
    }
    Some(Credential { username, password })
}

/// The answer of a grant socket: `match=yes|no`, plus `username`/`password` when matched and the
/// task has a credential.
fn answer(
    request: &BTreeMap<String, String>,
    key: &RepoKey,
    fill: &dyn Fn() -> Option<Credential>,
) -> String {
    if RepoKey::from_request(request).as_ref() != Some(key) {
        return "match=no\n\n".into();
    }
    match fill() {
        Some(c) if c.username.is_empty() => format!("match=yes\npassword={}\n\n", c.password),
        Some(c) => format!(
            "match=yes\nusername={}\npassword={}\n\n",
            c.username, c.password
        ),
        None => "match=yes\n\n".into(),
    }
}

/// A live grant: the socket server thread for one checkout. Dropping it removes the socket.
pub struct Grant {
    path: PathBuf,
}

impl Drop for Grant {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Opens the grant socket `<dir>/<pid>.sock` for `key`; answers come from `fill` (called at most
/// once, the result is kept in memory for this checkout only).
pub fn open_grant(
    dir: &Path,
    key: RepoKey,
    fill: Box<dyn Fn() -> Option<Credential> + Send + Sync>,
) -> std::io::Result<Grant> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let path = dir.join(format!("{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let cached: Arc<Mutex<Option<Option<Credential>>>> = Arc::new(Mutex::new(None));
    let fill: Arc<dyn Fn() -> Option<Credential> + Send + Sync> = Arc::from(fill);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let key = key.clone();
            let cached = cached.clone();
            let fill = fill.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                let Ok(text) = read_message(&mut stream) else {
                    return;
                };
                let request = parse_attrs(&text);
                let once = || {
                    let mut slot = cached.lock().unwrap_or_else(|e| e.into_inner());
                    slot.get_or_insert_with(|| fill()).clone()
                };
                let _ = stream.write_all(answer(&request, &key, &once).as_bytes());
            });
        }
    });
    Ok(Grant { path })
}

/// Exclusive per-URL lock (flock on `<locks>/<sha256>.lock`), waiting up to `timeout`.
pub struct UrlLock {
    _file: std::fs::File,
}

pub fn lock_url(locks: &Path, key: &RepoKey, timeout: Duration) -> Result<UrlLock, String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(locks)
        .map_err(|e| format!("{}: {e}", locks.display()))?;
    let path = locks.join(format!("{}.lock", key.lock_name()));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: flock on a file descriptor this function owns.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(UrlLock { _file: file });
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(format!("lock {}: {err}", path.display()));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "another checkout of {} is running (waited {} s)",
                key.display(),
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The URL of a `repo checkout <url>` invocation (first http(s) argument after `repo checkout`).
pub fn checkout_url(args: &[String]) -> Option<String> {
    let pos = args
        .windows(2)
        .position(|w| w[0] == "repo" && w[1] == "checkout")?;
    args[pos + 2..]
        .iter()
        .find(|a| {
            let l = a.to_ascii_lowercase();
            l.starts_with("https://") || l.starts_with("http://")
        })
        .cloned()
}

/// `env-profile`: point the task's `MULTICA_CLI_PATH` at the shim (the real path goes to
/// `FLEET_MULTICA_CLI_REAL`) and put the shim directory first on PATH. Only for tasks, only when
/// the shim exists and the feature is not turned off.
pub fn wrap_cli_path(env: &mut EnvMap, shim: &Path) {
    let get = |k: &str| env.get(k).cloned();
    if disabled(&get) || !env.get("MULTICA_TASK_ID").is_some_and(|s| !s.is_empty()) {
        return;
    }
    if !shim.is_file() {
        return;
    }
    let shim_s = shim.to_string_lossy().into_owned();
    if let Some(current) = env.get("MULTICA_CLI_PATH").cloned()
        && !current.is_empty()
        && current != shim_s
    {
        env.insert("FLEET_MULTICA_CLI_REAL".into(), current);
        env.insert("MULTICA_CLI_PATH".into(), shim_s);
    }
    if let Some(dir) = shim.parent().map(|d| d.to_string_lossy().into_owned()) {
        let path = env.get("PATH").cloned().unwrap_or_default();
        if !path.split(':').any(|p| p == dir) {
            let joined = if path.is_empty() {
                dir
            } else {
                format!("{dir}:{path}")
            };
            env.insert("PATH".into(), joined);
        }
    }
}

fn real_cli() -> Result<PathBuf, String> {
    let shim_dir = Path::new(SHIM).parent().unwrap_or(Path::new("/"));
    let shim_real = std::fs::canonicalize(SHIM).ok();
    let not_shim = |p: &Path| {
        let r = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        Some(&r) != shim_real.as_ref() && r.parent() != Some(shim_dir)
    };
    if let Some(real) = std_env("FLEET_MULTICA_CLI_REAL").filter(|s| !s.is_empty()) {
        let real = PathBuf::from(real);
        if not_shim(&real) {
            return Ok(real);
        }
    }
    for dir in std_env("PATH").unwrap_or_default().split(':') {
        if dir.is_empty() || Path::new(dir) == shim_dir {
            continue;
        }
        let candidate = Path::new(dir).join("multica");
        let executable = candidate
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if executable && not_shim(&candidate) {
            return Ok(candidate);
        }
    }
    Err("the real multica CLI was not found (FLEET_MULTICA_CLI_REAL, PATH)".into())
}

/// `fleet-agent multica-cli [args...]`.
pub fn main_multica_cli(args: Vec<String>) -> ! {
    use std::os::unix::process::CommandExt;
    let real = match real_cli() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("multica (fleet-agent): {e}");
            std::process::exit(127);
        }
    };
    let task = std_env("MULTICA_TASK_ID").filter(|t| {
        !t.is_empty()
            && t.len() <= 128
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    });
    let url = checkout_url(&args);
    let key = url.as_deref().and_then(RepoKey::from_url);
    let env: EnvMap = std::env::vars().collect();
    let fallback = crate::checkout_fallback::enabled(&env);
    let (Some(task), Some(key), true) = (task, key, !disabled(&std_env) || fallback) else {
        let err = Command::new(&real).args(&args).exec();
        eprintln!(
            "multica (fleet-agent): cannot run {}: {err}",
            real.display()
        );
        std::process::exit(127);
    };
    let (lock, grant) = if disabled(&std_env) {
        (None, None)
    } else {
        lend_credential(&task, key, &env)
    };
    let status = if fallback {
        run_capturing_stderr(&real, &args)
    } else {
        Command::new(&real)
            .args(&args)
            .status()
            .map(|s| (s, String::new()))
    };
    drop(grant);
    drop(lock);
    match status {
        Ok((s, _)) if s.success() => std::process::exit(0),
        Ok((_, stderr)) if fallback && stderr.contains(crate::checkout_fallback::REFUSAL) => {
            std::process::exit(clone_fallback(
                &args,
                url.as_deref().unwrap_or_default(),
                &task,
                &env,
            ))
        }
        Ok((s, _)) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("multica (fleet-agent): cannot run {}: {e}", real.display());
            std::process::exit(127);
        }
    }
}

/// Takes the per-URL lock and opens the grant socket for one checkout (both best effort).
fn lend_credential(task: &str, key: RepoKey, env: &EnvMap) -> (Option<UrlLock>, Option<Grant>) {
    let grants = runtime_dir(&std_env, "FLEET_GIT_GRANT_DIR", "git-grants").join(task);
    let locks = runtime_dir(&std_env, "FLEET_GIT_GRANT_LOCK_DIR", "git-grant-locks");
    let timeout = std_env("FLEET_GIT_GRANT_LOCK_TIMEOUT")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(120);
    let lock = match lock_url(&locks, &key, Duration::from_secs(timeout)) {
        Ok(l) => l,
        Err(e) if e.starts_with("another checkout") => {
            eprintln!("multica (fleet-agent): {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("multica (fleet-agent): WARN: no git credential grant ({e})");
            return (None, None);
        }
    };
    let env = env.clone();
    let fill_key = key.clone();
    match open_grant(
        &grants,
        key,
        Box::new(move || credential_fill(&fill_key, &env)),
    ) {
        Ok(g) => (Some(lock), Some(g)),
        Err(e) => {
            eprintln!("multica (fleet-agent): WARN: no git credential grant ({e})");
            (Some(lock), None)
        }
    }
}

/// Runs the real CLI with stdout inherited and stderr passed through while it is kept (the last
/// 64 KiB) to recognise the daemon's refusal.
fn run_capturing_stderr(
    real: &Path,
    args: &[String],
) -> std::io::Result<(std::process::ExitStatus, String)> {
    let mut child = Command::new(real)
        .args(args)
        .stderr(Stdio::piped())
        .spawn()?;
    let mut kept: Vec<u8> = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let mut buf = [0u8; 8192];
        let mut out = std::io::stderr();
        loop {
            match err.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = out.write_all(&buf[..n]);
                    kept.extend_from_slice(&buf[..n]);
                    let max = MAX_MESSAGE as usize;
                    if kept.len() > max {
                        kept.drain(..kept.len() - max);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    let status = child.wait()?;
    Ok((status, String::from_utf8_lossy(&kept).into_owned()))
}

/// The daemon refused a checkout the runtime owner did not trigger: clone it in the task's own
/// environment instead (`crate::checkout_fallback`). Prints the path like the real CLI.
fn clone_fallback(args: &[String], url: &str, task: &str, env: &EnvMap) -> i32 {
    use crate::checkout_fallback as fb;
    eprintln!(
        "multica (fleet-agent): clone fallback: cloning {url} with this agent's own git credential \
         ({}=off disables this)",
        fb::SWITCH
    );
    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("multica (fleet-agent): clone fallback: working directory: {e}");
            return 1;
        }
    };
    let agent = env.get("MULTICA_AGENT_NAME").cloned().unwrap_or_default();
    let branch = fb::branch_name(&agent, task);
    match fb::checkout(env, &cwd, url, &fb::parse_options(args), &branch) {
        Ok(c) => {
            println!("{}", c.path.display());
            match (&c.branch, c.kept) {
                (Some(b), _) => eprintln!(
                    "Checked out {url} → {} (branch: {b}, clone fallback)",
                    c.path.display()
                ),
                (None, _) => eprintln!(
                    "Kept existing checkout of {url} at {} (fetched, clone fallback)",
                    c.path.display()
                ),
            }
            0
        }
        Err(e) => {
            eprintln!("multica (fleet-agent): clone fallback failed: {e}");
            1
        }
    }
}

/// Asks every live grant socket below `grants` (`<task>/<pid>.sock`); returns the credential of
/// the one socket that matched, `Err` when more than one matched.
pub fn query_grants(
    grants: &Path,
    request: &BTreeMap<String, String>,
) -> Result<Option<Credential>, String> {
    let Some(key) = RepoKey::from_request(request) else {
        return Ok(None);
    };
    let message = format!(
        "protocol={}\nhost={}\npath={}\n\n",
        key.protocol, key.host, key.path
    );
    let mut sockets: Vec<PathBuf> = Vec::new();
    for task in std::fs::read_dir(grants).into_iter().flatten().flatten() {
        for entry in std::fs::read_dir(task.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "sock") {
                sockets.push(p);
            }
        }
    }
    sockets.sort();
    let mut matched: Vec<Option<Credential>> = Vec::new();
    for socket in sockets {
        let Ok(mut stream) = UnixStream::connect(&socket) else {
            continue; // stale socket of a wrapper that is gone
        };
        let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
        if stream.write_all(message.as_bytes()).is_err() {
            continue;
        }
        let Ok(text) = read_message(&mut stream) else {
            continue;
        };
        let attrs = parse_attrs(&text);
        if attrs.get("match").map(String::as_str) != Some("yes") {
            continue;
        }
        let cred = attrs
            .get("password")
            .filter(|p| clean(p))
            .map(|p| Credential {
                username: attrs.get("username").cloned().unwrap_or_default(),
                password: p.clone(),
            });
        matched.push(cred);
    }
    match matched.len() {
        0 => Ok(None),
        1 => Ok(matched.pop().flatten()),
        n => Err(format!(
            "ambiguous grant for {}: {n} checkouts offer a credential, none used",
            key.display()
        )),
    }
}

/// `fleet-agent git-credential <get|store|erase>` (git credential helper protocol).
pub fn main_git_credential(args: Vec<String>) {
    let mut input = String::new();
    let _ = std::io::stdin()
        .take(MAX_MESSAGE)
        .read_to_string(&mut input);
    if args.first().map(String::as_str) != Some("get")
        || disabled(&std_env)
        || std_env(INNER).is_some()
    {
        return;
    }
    let request = parse_attrs(&input);
    let grants = runtime_dir(&std_env, "FLEET_GIT_GRANT_DIR", "git-grants");
    match query_grants(&grants, &request) {
        Ok(Some(c)) => {
            let mut out = String::new();
            if !c.username.is_empty() {
                out.push_str(&format!("username={}\n", c.username));
            }
            out.push_str(&format!("password={}\n", c.password));
            let _ = std::io::stdout().write_all(out.as_bytes());
        }
        Ok(None) => {}
        Err(e) => eprintln!("fleet-agent git-credential: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(protocol: &str, host: &str, path: &str) -> BTreeMap<String, String> {
        [("protocol", protocol), ("host", host), ("path", path)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn cred(user: &str, password: &str) -> Credential {
        Credential {
            username: user.into(),
            password: password.into(),
        }
    }

    #[test]
    fn repo_key_normalizes() {
        let a = RepoKey::from_url("https://user@Git.K8s.lan:443/r/nixos-k3s.git/").unwrap();
        let b = RepoKey::from_request(&req("https", "git.k8s.lan", "r/nixos-k3s")).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.path, "r/nixos-k3s");
        assert_ne!(
            RepoKey::from_url("https://git.k8s.lan:8443/r/nixos-k3s"),
            Some(b.clone())
        );
        assert_ne!(RepoKey::from_url("http://git.k8s.lan/r/nixos-k3s"), Some(b));
        assert_eq!(RepoKey::from_url("ssh://git@host/r/x"), None);
        assert_eq!(RepoKey::from_url("https://host"), None);
        // without useHttpPath git sends no path: never matches
        let mut no_path = req("https", "git.k8s.lan", "");
        no_path.remove("path");
        assert_eq!(RepoKey::from_request(&no_path), None);
    }

    #[test]
    fn finds_checkout_url() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            checkout_url(&a(&["repo", "checkout", "--ref", "main", "https://h/r/x"])),
            Some("https://h/r/x".into())
        );
        assert_eq!(
            checkout_url(&a(&[
                "--output",
                "json",
                "repo",
                "checkout",
                "HTTPS://h/r/x"
            ])),
            Some("HTTPS://h/r/x".into())
        );
        assert_eq!(checkout_url(&a(&["repo", "checkout", "git@h:r/x"])), None);
        assert_eq!(checkout_url(&a(&["issue", "get", "https://h/r/x"])), None);
    }

    #[test]
    fn wraps_cli_path_for_tasks_only() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("multica");
        std::fs::write(&shim, "#!/bin/sh\n").unwrap();
        let shim_dir = dir.path().to_string_lossy().into_owned();
        let mut env: EnvMap = [
            ("MULTICA_TASK_ID", "t1"),
            ("MULTICA_CLI_PATH", "/usr/local/bin/multica"),
            ("PATH", "/usr/bin"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        wrap_cli_path(&mut env, &shim);
        assert_eq!(env["MULTICA_CLI_PATH"], shim.to_string_lossy());
        assert_eq!(env["FLEET_MULTICA_CLI_REAL"], "/usr/local/bin/multica");
        assert_eq!(env["PATH"], format!("{shim_dir}:/usr/bin"));
        // idempotent
        wrap_cli_path(&mut env, &shim);
        assert_eq!(env["FLEET_MULTICA_CLI_REAL"], "/usr/local/bin/multica");
        assert_eq!(env["PATH"], format!("{shim_dir}:/usr/bin"));
        // probes (no task) and FLEET_GIT_GRANT=off stay untouched
        for extra in [("MULTICA_TASK_ID", ""), ("FLEET_GIT_GRANT", "off")] {
            let mut e: EnvMap = [
                ("MULTICA_TASK_ID", "t1"),
                ("MULTICA_CLI_PATH", "/usr/local/bin/multica"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            e.insert(extra.0.into(), extra.1.into());
            wrap_cli_path(&mut e, &shim);
            assert_eq!(e["MULTICA_CLI_PATH"], "/usr/local/bin/multica");
        }
    }

    #[test]
    fn grant_answers_only_its_url_and_never_twice_fills() {
        let dir = tempfile::tempdir().unwrap();
        let key = RepoKey::from_url("https://git.k8s.lan/r/nixos-k3s").unwrap();
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        let grant = open_grant(
            &dir.path().join("task-a"),
            key,
            Box::new(move || {
                *c.lock().unwrap() += 1;
                Some(cred("git", "token-a"))
            }),
        )
        .unwrap();
        let want = req("https", "git.k8s.lan", "r/nixos-k3s.git");
        assert_eq!(
            query_grants(dir.path(), &want).unwrap(),
            Some(cred("git", "token-a"))
        );
        assert_eq!(
            query_grants(dir.path(), &want).unwrap(),
            Some(cred("git", "token-a"))
        );
        assert_eq!(*calls.lock().unwrap(), 1);
        // other repo, other host, other scheme: nothing
        for other in [
            req("https", "git.k8s.lan", "r/other"),
            req("https", "git.example.com", "r/nixos-k3s"),
            req("http", "git.k8s.lan", "r/nixos-k3s"),
        ] {
            assert_eq!(query_grants(dir.path(), &other).unwrap(), None);
        }
        drop(grant);
        // socket removed: nothing
        assert_eq!(query_grants(dir.path(), &want).unwrap(), None);
    }

    #[test]
    fn matched_grant_without_credential_and_stale_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let key = RepoKey::from_url("https://h/r/x").unwrap();
        let _g = open_grant(&dir.path().join("b"), key, Box::new(|| None)).unwrap();
        // a socket file nobody listens on
        let stale = dir.path().join("dead");
        std::fs::create_dir_all(&stale).unwrap();
        drop(UnixListener::bind(stale.join("1.sock")).unwrap());
        assert_eq!(
            query_grants(dir.path(), &req("https", "h", "r/x")).unwrap(),
            None
        );
    }

    #[test]
    fn two_grants_for_one_url_are_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let key = RepoKey::from_url("https://h/r/x").unwrap();
        // the same process opens both: give them distinct task directories
        let _a = open_grant(
            &dir.path().join("a"),
            key.clone(),
            Box::new(|| Some(cred("a", "token-a"))),
        )
        .unwrap();
        let _b = open_grant(
            &dir.path().join("b"),
            key,
            Box::new(|| Some(cred("b", "token-b"))),
        )
        .unwrap();
        let err = query_grants(dir.path(), &req("https", "h", "r/x")).unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(!err.contains("token-"), "{err}");
    }

    #[test]
    fn url_lock_serializes_and_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let key = RepoKey::from_url("https://h/r/x.git").unwrap();
        let other = RepoKey::from_url("https://h/r/y").unwrap();
        let held = lock_url(dir.path(), &key, Duration::from_secs(1)).unwrap();
        // flock is per open file description: a second open in the same process conflicts too
        let err = lock_url(
            dir.path(),
            &RepoKey::from_url("https://H/r/x").unwrap(),
            Duration::from_millis(300),
        )
        .err()
        .unwrap();
        assert!(err.contains("another checkout of https://h/r/x"), "{err}");
        let _y = lock_url(dir.path(), &other, Duration::from_millis(300)).unwrap();
        drop(held);
        let _again = lock_url(dir.path(), &key, Duration::from_millis(300)).unwrap();
        // lock files are empty
        for e in std::fs::read_dir(dir.path()).unwrap() {
            assert_eq!(e.unwrap().metadata().unwrap().len(), 0);
        }
    }

    #[test]
    fn credential_fill_uses_task_env_helper() {
        let home = tempfile::tempdir().unwrap();
        let key = RepoKey::from_url("https://git.example.test/r/x").unwrap();
        let env: EnvMap = [
            ("PATH", std::env::var("PATH").unwrap_or_default().as_str()),
            ("HOME", &home.path().to_string_lossy()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "credential.https://git.example.test.helper"),
            (
                "GIT_CONFIG_VALUE_0",
                "!f() { test \"$1\" = get && printf 'username=u\\npassword=%s\\n' \"$TASK_TOKEN\"; }; f",
            ),
            ("TASK_TOKEN", "secret-1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(credential_fill(&key, &env), Some(cred("u", "secret-1")));
        let other = RepoKey::from_url("https://elsewhere.test/r/x").unwrap();
        assert_eq!(credential_fill(&other, &env), None);
    }
}
