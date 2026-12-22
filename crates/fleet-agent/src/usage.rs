//! Plan limits of the CLI logins on this machine (`GET /v1/usage`, HOME-51).
//!
//! Replaces the Python collectors of the multica-agent-runtime web UI (`usage_cli.py`,
//! `agents_info.py`): the credentials are found the same way, the providers are asked with the
//! portal's `plan-limits` crate. Only the limit windows (used percent, reset) are reported; the
//! harnesses' token statistics are not collected any more.
//!
//! Credentials (deduplicated, never returned — only a hash prefix as id and, for Go keys, the last
//! four characters):
//!
//! - Claude: `claudeAiOauth.accessToken` of `.credentials.json` in `$CLAUDE_CONFIG_DIR` (or
//!   `~/.claude`) and in the task sandbox's per-agent homes (`/data/agent-homes/*/.claude`),
//!   `CLAUDE_CODE_OAUTH_TOKEN` in fleet-agent's environment and in the agent profiles;
//! - OpenCode Go: the `opencode-go` key of Pi's and Oh My Pi's `auth.json` (and Oh My Pi's
//!   `agent.db`, read with the `sqlite3` CLI) in the same homes, `OPENCODE_API_KEY` in the
//!   environment and in the agent profiles.
//!
//! Values from agent profiles are labelled `agent profile <name>, …`, so the portal recognises
//! subscriptions (`sub_<id>`). Answers are cached per credential
//! (`FLEET_AGENT_USAGE_CACHE_SECONDS`, default 300).

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use futures_util::future::join_all;
use plan_limits::{Kind, LimitGroup};
use serde_json::{Value, json};

use crate::AgentState;

pub const CLAUDE_TOKEN_VAR: &str = "CLAUDE_CODE_OAUTH_TOKEN";
pub const GO_KEY_VAR: &str = "OPENCODE_API_KEY";
const GO_PROVIDER: &str = "opencode-go";
const EXPIRED: &str = "token expired · run claude to refresh the login";

/// Where fleet-agent looks for credentials.
#[derive(Clone, Debug)]
pub struct Sources {
    pub home: PathBuf,
    /// `$CLAUDE_CONFIG_DIR`, else `<home>/.claude`.
    pub claude_config_dir: Option<PathBuf>,
    /// Per-agent homes of the task sandbox (`/data/agent-homes`).
    pub agent_homes: PathBuf,
    /// Mounted agent profiles (`$AGENT_PROFILES_DIR`).
    pub profiles_dir: PathBuf,
    /// `CLAUDE_CODE_OAUTH_TOKEN` / `OPENCODE_API_KEY` of fleet-agent's environment.
    pub env_claude_token: Option<String>,
    pub env_go_key: Option<String>,
    /// The `sqlite3` CLI for Oh My Pi's `agent.db`.
    pub sqlite3: String,
}

impl Default for Sources {
    fn default() -> Self {
        Sources {
            home: PathBuf::from("/home/agent"),
            claude_config_dir: None,
            agent_homes: PathBuf::from("/data/agent-homes"),
            profiles_dir: PathBuf::from(crate::sync::DEFAULT_PROFILES_DIR),
            env_claude_token: None,
            env_go_key: None,
            sqlite3: "sqlite3".into(),
        }
    }
}

/// One credential and where it was found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub cred: String,
    pub sources: Vec<String>,
    pub subscription: String,
    pub expires_at: Option<f64>,
    /// Found in a CLI login file (not only in the environment or a profile).
    pub login_file: bool,
}

fn add<'a>(
    found: &'a mut Vec<Found>,
    cred: &str,
    source: String,
    login_file: bool,
) -> Option<&'a mut Found> {
    let cred = cred.trim();
    if cred.is_empty() || cred == "CHANGEME" {
        return None;
    }
    let i = match found.iter().position(|f| f.cred == cred) {
        Some(i) => i,
        None => {
            found.push(Found {
                cred: cred.to_string(),
                ..Default::default()
            });
            found.len() - 1
        }
    };
    let f = &mut found[i];
    if !f.sources.contains(&source) {
        f.sources.push(source);
    }
    f.login_file |= login_file;
    Some(f)
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "reading credential source failed");
            return None;
        }
    };
    if raw.is_empty() {
        return None;
    }
    if raw.len() > 1 << 20 {
        tracing::warn!(path = %path.display(), bytes = raw.len(), "credential source is too large");
        return None;
    }
    match serde_json::from_slice(&raw) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "credential source is not valid JSON");
            None
        }
    }
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Sub-directories of the per-agent homes, sorted.
fn agent_homes(src: &Sources) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(&src.agent_homes)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn base_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `{value: [profile names]}` of one variable over the mounted agent profiles
/// (`<name>.json` with `vars`).
pub fn profile_values(dir: &Path, var: &str) -> BTreeMap<String, Vec<String>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter(|e| {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    n.ends_with(".json") && !n.starts_with('.')
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in files {
        let Some(doc) = read_json(&path) else {
            continue;
        };
        let file = base_name(&path);
        let name = file.strip_suffix(".json").unwrap_or(&file).to_string();
        if let Some(v) = doc["vars"][var].as_str().map(str::trim)
            && !v.is_empty()
            && v != "CHANGEME"
        {
            let names = out.entry(v.to_string()).or_default();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    for names in out.values_mut() {
        names.sort();
    }
    out
}

fn add_profiles(found: &mut Vec<Found>, dir: &Path, var: &str) {
    for (value, names) in profile_values(dir, var) {
        add(
            found,
            &value,
            format!("agent profile {}", names.join(", ")),
            false,
        );
    }
}

/// Every distinct Claude subscription access token on this machine.
pub fn claude_tokens(src: &Sources) -> Vec<Found> {
    let own = src
        .claude_config_dir
        .clone()
        .unwrap_or_else(|| src.home.join(".claude"));
    let own_real = canonical(&own);
    let mut dirs = vec![own];
    dirs.extend(agent_homes(src).into_iter().map(|h| h.join(".claude")));
    let mut seen = vec![];
    let mut found = vec![];
    for dir in dirs {
        let real = canonical(&dir);
        if seen.contains(&real) {
            continue;
        }
        seen.push(real.clone());
        let Some(doc) = read_json(&dir.join(".credentials.json")) else {
            continue;
        };
        let oauth = &doc["claudeAiOauth"];
        let Some(token) = oauth["accessToken"].as_str() else {
            continue;
        };
        let label = if real == own_real {
            "claude".to_string()
        } else {
            format!(
                "claude ({})",
                real.parent().map(base_name).unwrap_or_default()
            )
        };
        if let Some(f) = add(&mut found, token, label, true) {
            if let Some(e) = oauth["expiresAt"].as_f64() {
                f.expires_at = Some(if e > 1e12 { e / 1000.0 } else { e });
            }
            if let Some(s) = oauth["subscriptionType"].as_str() {
                f.subscription = s.to_string();
            }
        }
    }
    if let Some(t) = &src.env_claude_token {
        add(&mut found, t, CLAUDE_TOKEN_VAR.into(), false);
    }
    add_profiles(&mut found, &src.profiles_dir, CLAUDE_TOKEN_VAR);
    add_profiles(&mut found, &src.profiles_dir, "ANTHROPIC_OAUTH_TOKEN");
    found
}

fn auth_json_key(path: &Path) -> String {
    read_json(path)
        .and_then(|d| d[GO_PROVIDER]["key"].as_str().map(|k| k.trim().to_string()))
        .unwrap_or_default()
}

/// `opencode-go` API keys of Oh My Pi's `agent.db` (unsealed, not disabled), read-only through
/// the `sqlite3` CLI.
async fn omp_db_keys(sqlite3: &str, path: &Path) -> Vec<String> {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) == 0 {
        return vec![];
    }
    let query = |sql: String| async move {
        let run = tokio::process::Command::new(sqlite3)
            .arg("-readonly")
            .arg("-json")
            .arg(path)
            .arg(sql)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_secs(3), run).await {
            Ok(Ok(o)) if o.status.success() => {
                match serde_json::from_slice::<Vec<Value>>(&o.stdout) {
                    Ok(rows) => rows,
                    Err(e) => {
                        tracing::warn!(sqlite3, path = %path.display(), error = %e, "parsing sqlite3 output failed");
                        vec![]
                    }
                }
            }
            Ok(Ok(o)) => {
                tracing::warn!(sqlite3, path = %path.display(), status = %o.status, stderr = %String::from_utf8_lossy(&o.stderr).trim(), "sqlite3 query failed");
                vec![]
            }
            Ok(Err(e)) => {
                tracing::warn!(sqlite3, path = %path.display(), error = %e, "running sqlite3 failed");
                vec![]
            }
            Err(_) => {
                tracing::warn!(sqlite3, path = %path.display(), "sqlite3 query timed out");
                vec![]
            }
        }
    };
    let columns: Vec<String> =
        query("SELECT name FROM pragma_table_info('auth_credentials')".into())
            .await
            .iter()
            .filter_map(|r| r["name"].as_str().map(String::from))
            .collect();
    let has = |c: &str| columns.iter().any(|x| x == c);
    if !(has("provider") && has("credential_type") && has("data")) {
        return vec![];
    }
    let mut sql = format!(
        "SELECT data FROM auth_credentials WHERE provider = '{GO_PROVIDER}' AND credential_type = 'api_key'"
    );
    if has("disabled_cause") {
        sql.push_str(" AND disabled_cause IS NULL");
    }
    if has("salt") {
        sql.push_str(" AND salt IS NULL"); // sealed (encrypted) rows
    }
    query(sql)
        .await
        .iter()
        .filter_map(|r| r["data"].as_str())
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|d| d["key"].as_str().map(|k| k.trim().to_string()))
        .filter(|k| !k.is_empty())
        .collect()
}

/// Every distinct OpenCode Go key on this machine.
pub async fn go_keys(src: &Sources) -> Vec<Found> {
    let own_real = canonical(&src.home);
    let mut homes = vec![(src.home.clone(), String::new())];
    for h in agent_homes(src) {
        if canonical(&h) != own_real {
            let suffix = format!(" ({})", base_name(&h));
            homes.push((h, suffix));
        }
    }
    let mut found = vec![];
    for (home, suffix) in homes {
        let files = [
            (home.join(".pi/agent/auth.json"), "pi"),
            (home.join(".omp/agent/auth.json"), "omp"),
        ];
        for (path, cli) in files {
            add(
                &mut found,
                &auth_json_key(&path),
                format!("{cli}{suffix}"),
                true,
            );
        }
        for key in omp_db_keys(&src.sqlite3, &home.join(".omp/agent/agent.db")).await {
            add(&mut found, &key, format!("omp{suffix}"), true);
        }
    }
    if let Some(k) = &src.env_go_key {
        add(&mut found, k, GO_KEY_VAR.into(), false);
    }
    add_profiles(&mut found, &src.profiles_dir, GO_KEY_VAR);
    found
}

/// A short, stable id of a credential that does not reveal it.
fn cred_id(cred: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cred.hash(&mut h);
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

async fn groups(st: &AgentState, kind: Kind, found: Vec<Found>) -> Vec<LimitGroup> {
    if !st.limit_endpoints.enabled(kind) {
        return vec![];
    }
    let now = plan_limits::now_secs();
    let checks = found.iter().map(|f| async move {
        if kind == Kind::Claude && f.expires_at.is_some_and(|e| e <= now) {
            return st.limits.record(kind, &f.cred, now, Err(EXPIRED.into()));
        }
        st.limits
            .check(
                &st.http,
                &st.limit_endpoints,
                kind,
                &f.cred,
                st.usage_cache_ttl,
            )
            .await
    });
    let checked = join_all(checks).await;
    found
        .iter()
        .zip(checked)
        .filter(|(f, c)| match kind {
            // a long-lived setup-token in the environment or a profile cannot read plan limits;
            // a refused machine login is worth showing
            Kind::Claude => !(c.nothing_to_show() && !f.login_file),
            // a key without Go subscription is not a Go login
            Kind::Go => !c.nothing_to_show(),
        })
        .map(|(f, c)| LimitGroup {
            id: cred_id(&f.cred),
            sources: f.sources.clone(),
            subscription: Some(f.subscription.clone()).filter(|s| !s.is_empty()),
            key_hint: if kind == Kind::Go {
                plan_limits::key_hint(&f.cred)
            } else {
                String::new()
            },
            ..c.group()
        })
        .collect()
}

/// The machine's plan limits: `{"generated_at", "claude_limits": [...], "opencode_go": [...]}`.
pub async fn collect(st: &AgentState) -> Value {
    let claude = claude_tokens(&st.usage_sources);
    let go = go_keys(&st.usage_sources).await;
    let keep: Vec<(Kind, String)> = claude
        .iter()
        .map(|f| (Kind::Claude, f.cred.clone()))
        .chain(go.iter().map(|f| (Kind::Go, f.cred.clone())))
        .collect();
    let (claude, go) = tokio::join!(groups(st, Kind::Claude, claude), groups(st, Kind::Go, go));
    st.limits.retain(&keep);
    json!({
        "generated_at": plan_limits::now_secs(),
        "claude_limits": claude,
        "opencode_go": go,
    })
}

pub async fn usage(State(st): State<Arc<AgentState>>) -> Json<Value> {
    Json(collect(&st).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn sources(root: &Path) -> Sources {
        Sources {
            home: root.join("home"),
            agent_homes: root.join("agent-homes"),
            profiles_dir: root.join("profiles"),
            sqlite3: "/nonexistent/sqlite3".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn finds_credentials_in_login_files_env_and_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(
            &r.join("home/.claude/.credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "tok-a", "expiresAt": 1797268800000, "subscriptionType": "max"}}"#,
        );
        write(
            &r.join("agent-homes/agent-x/.claude/.credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "tok-b"}}"#,
        );
        write(
            &r.join("profiles/sub_claude_max.json"),
            r#"{"vars": {"CLAUDE_CODE_OAUTH_TOKEN": "tok-a", "OPENCODE_API_KEY": "go-key-1234"}}"#,
        );
        write(
            &r.join("profiles/gh.json"),
            r#"{"vars": {"CLAUDE_CODE_OAUTH_TOKEN": "tok-c"}}"#,
        );
        write(
            &r.join("profiles/x.json"),
            r#"{"vars": {"OPENCODE_API_KEY": "CHANGEME"}}"#,
        );
        write(
            &r.join("agent-homes/agent-x/.pi/agent/auth.json"),
            r#"{"opencode-go": {"key": "go-key-5678"}}"#,
        );
        write(&r.join("profiles/..data/ignored.json"), "{}");
        let mut src = sources(r);
        src.env_claude_token = Some(" tok-env ".into());
        let c = claude_tokens(&src);
        assert_eq!(
            c.iter().map(|f| f.cred.as_str()).collect::<Vec<_>>(),
            ["tok-a", "tok-b", "tok-env", "tok-c"]
        );
        assert_eq!(c[0].sources, ["claude", "agent profile sub_claude_max"]);
        assert_eq!(
            (c[0].subscription.as_str(), c[0].expires_at),
            ("max", Some(1797268800.0))
        );
        assert!(c[0].login_file && !c[2].login_file);
        assert_eq!(c[1].sources, ["claude (agent-x)"]);
        assert_eq!(c[3].sources, ["agent profile gh"]);
        let g = go_keys(&src).await;
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].sources, ["pi (agent-x)"]);
        assert_eq!(g[1].sources, ["agent profile sub_claude_max"]);
    }

    #[tokio::test]
    async fn reports_windows_per_credential() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .and(header("authorization", "Bearer tok-a"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "five_hour": {"utilization": 40, "resets_at": "2026-12-18T20:00:00Z"},
                "seven_day": {"utilization": 10},
                "seven_day_opus": {"utilization": 1}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .and(header("authorization", "Bearer tok-setup"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zen/go/v1/usage"))
            .and(header("authorization", "Bearer go-key-1234"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"usage": {
                "rolling": {"percent": 5, "status": "ok"},
                "weekly": {"percent": 15},
                "monthly": {"percent": 25}
            }})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zen/go/v1/usage"))
            .and(header("authorization", "Bearer zen-key-0000"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(
            &r.join("home/.claude/.credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "tok-a", "subscriptionType": "pro"}}"#,
        );
        write(
            &r.join("agent-homes/old/.claude/.credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "tok-old", "expiresAt": 1000}}"#,
        );
        write(
            &r.join("home/.pi/agent/auth.json"),
            r#"{"opencode-go": {"key": "go-key-1234"}}"#,
        );
        let mut s = AgentState::new("t".into(), "http://127.0.0.1:9".into(), vec![]);
        s.usage_sources = sources(r);
        s.usage_sources.env_claude_token = Some("tok-setup".into());
        s.usage_sources.env_go_key = Some("zen-key-0000".into());
        s.limit_endpoints = plan_limits::Endpoints {
            claude_usage_url: format!("{}/api/oauth/usage", server.uri()),
            claude_probe_url: "off".into(),
            go_url: format!("{}/zen/go/v1/usage", server.uri()),
            ..Default::default()
        };
        let v = collect(&s).await;
        let claude = v["claude_limits"].as_array().unwrap();
        assert_eq!(claude.len(), 2, "{v}"); // the setup-token is left out
        assert_eq!(claude[0]["sources"], json!(["claude"]));
        assert_eq!(claude[0]["subscription"], "pro");
        assert_eq!(claude[0]["windows"].as_array().unwrap().len(), 2);
        assert_eq!(claude[0]["windows"][0]["percent"], 40.0);
        assert_eq!(claude[1]["error"], EXPIRED);
        assert!(!v.to_string().contains("tok-a"), "credentials never leave");
        let go = v["opencode_go"].as_array().unwrap();
        assert_eq!(go.len(), 1, "{v}"); // the Zen key is not a Go login
        assert_eq!(go[0]["key_hint"], "…1234");
        assert_eq!(go[0]["windows"][2]["label"], "Month");
        // cached: the usage endpoint is asked once (expect(1))
        collect(&s).await;
    }
}
