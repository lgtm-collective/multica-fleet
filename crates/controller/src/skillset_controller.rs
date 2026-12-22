//! Reconciles Git-backed `SharedSkillset`s: fetches the configured repository at the configured
//! interval, validates the markdown skills, writes the resolved content to a cache ConfigMap in
//! the system namespace and records the sync state in the resource status. Inline skill sets are
//! left alone.
//!
//! The actual Git fetch uses the `git` binary in the controller image (HTTPS only, non-interactive).
//! Credentials come from a Secret in the system namespace (`username`/`password` or `bearer`) and
//! are passed to git through a host-scoped `http.<url>.extraHeader` environment config, never on
//! the command line or in logs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use api::Condition;
use api::shared_skillset::{
    self as ss, CACHE_KEY, CACHE_LABEL, GIT_AUTH_BEARER, GIT_AUTH_PASSWORD, GIT_AUTH_USERNAME,
    GitSource, MAX_GIT_SKILLSET_BYTES, SharedSkillset, SharedSkillsetStatus,
};
use base64::Engine;
use futures::StreamExt;
use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::watcher;
use kube::{Resource, ResourceExt};
use tracing::{info, warn};

use crate::Ctx;
use crate::account::MANAGER;

const GIT_TIMEOUT: Duration = Duration::from_secs(90);
const RETRY_MAX: Duration = Duration::from_secs(300);
const MAX_TREE_ENTRIES: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("kubernetes: {0}")]
    Kube(#[from] kube::Error),
}

#[derive(Debug)]
struct SyncError {
    reason: &'static str,
    message: String,
}

impl SyncError {
    fn auth(message: impl Into<String>) -> Self {
        Self {
            reason: "AuthFailed",
            message: message.into(),
        }
    }
    fn fetch(message: impl Into<String>) -> Self {
        Self {
            reason: "FetchFailed",
            message: message.into(),
        }
    }
    fn content(message: impl Into<String>) -> Self {
        Self {
            reason: "InvalidContent",
            message: message.into(),
        }
    }
    fn too_large(message: impl Into<String>) -> Self {
        Self {
            reason: "TooLarge",
            message: message.into(),
        }
    }
}

pub async fn run(ctx: Arc<Ctx>) {
    let client = ctx.client.clone();
    let system_ns = ctx.config.system_namespace.clone();
    let metrics = ctx.metrics.clone();
    metrics.skillsets_loop.start();
    Controller::new(
        Api::<SharedSkillset>::namespaced(client.clone(), &system_ns),
        watcher::Config::default(),
    )
    .owns(
        Api::<ConfigMap>::namespaced(client, &system_ns),
        watcher::Config::default().labels(&format!("{}=true", CACHE_LABEL)),
    )
    .with_config(crate::controller_config())
    .shutdown_on_signal()
    .run(reconcile, error_policy, ctx)
    .for_each(|res| {
        let metrics = metrics.clone();
        async move {
            let l = &metrics.skillsets_loop;
            match res {
                Ok((obj, _)) => {
                    l.reconciled(true);
                    info!(skillset = %obj.name, "reconciled")
                }
                Err(kube::runtime::controller::Error::ObjectNotFound(obj)) => {
                    l.reconciled(true);
                    tracing::debug!(skillset = %obj.name, "gone, skipped")
                }
                Err(e) => {
                    l.reconciled(false);
                    warn!("skillset reconcile failed: {e}")
                }
            }
        }
    })
    .await;
    metrics.skillsets_loop.stop();
}

fn error_policy(_obj: Arc<SharedSkillset>, err: &Error, _: Arc<Ctx>) -> Action {
    warn!(error = %err, "skillset reconcile failed");
    Action::requeue(Duration::from_secs(30))
}

fn ssa() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

async fn reconcile(obj: Arc<SharedSkillset>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let name = obj.name_any();
    let ns = ctx.config.system_namespace.clone();
    let cm_api = Api::<ConfigMap>::namespaced(ctx.client.clone(), &ns);
    let cm_name = ss::cache_name(&name);

    // Inline sets need no sync loop; a former Git set's cache is removed.
    if ss::git_source(&obj.spec).is_none() {
        delete_ignore_404(&cm_api, &cm_name).await?;
        if let Some(status) = &obj.status
            && *status != SharedSkillsetStatus::default()
        {
            write_status(&ctx, &obj, &SharedSkillsetStatus::default()).await?;
        }
        return Ok(Action::await_change());
    }
    let git = ss::git_source(&obj.spec).cloned().unwrap_or_default();
    let interval = ss::git_interval(&git);
    let delay = |synced: Option<bool>| {
        if synced == Some(false) {
            interval.min(RETRY_MAX)
        } else {
            interval
        }
    };

    // Do not fetch again immediately after our own status patch: wait for the scheduled time.
    // If the cache ConfigMap disappeared (deleted or GC'd), sync immediately instead.
    if let Some(status) = &obj.status
        && status.observed_generation == obj.meta().generation
        && let Some(last) = status
            .last_checked_at
            .as_deref()
            .and_then(|s| s.parse::<k8s_openapi::jiff::Timestamp>().ok())
    {
        let cache_missing =
            synced_of(status) == Some(true) && cm_api.get_opt(&cm_name).await?.is_none();
        if !cache_missing {
            let due = delay(synced_of(status));
            let elapsed_ms = k8s_openapi::jiff::Timestamp::now()
                .as_millisecond()
                .saturating_sub(last.as_millisecond())
                .max(0) as u64;
            if elapsed_ms < due.as_millis() as u64 {
                let wait = due.as_millis() as u64 - elapsed_ms;
                return Ok(Action::requeue(Duration::from_millis(wait.max(1_000))));
            }
        }
    }

    let prev = obj.status.clone().unwrap_or_default();
    let now = k8s_openapi::jiff::Timestamp::now().to_string();
    let result = match ss::validate(&name, &obj.spec) {
        Err(message) => Err(SyncError {
            reason: "InvalidSpec",
            message,
        }),
        Ok(()) => sync(&ctx, &git).await,
    };

    match result {
        Ok(synced) => {
            let content_json = serde_json::to_string(&synced.skills)
                .map_err(|e| Error::Kube(kube::Error::Service(e.into())))?;
            let existing = cm_api.get_opt(&cm_name).await?;
            let changed = !cache_matches(existing.as_ref(), &content_json, &obj);
            if changed {
                let cm = cache_configmap(&name, &ns, &content_json, &obj);
                cm_api.patch(&cm_name, &ssa(), &Patch::Apply(&cm)).await?;
            }
            let last_synced_at = if changed {
                Some(now.clone())
            } else {
                prev.last_synced_at.clone().or(Some(now.clone()))
            };
            let status = SharedSkillsetStatus {
                observed_generation: obj.meta().generation,
                resolved_ref: synced.resolved_ref.clone(),
                resolved_commit: synced.commit.clone(),
                last_checked_at: Some(now),
                last_synced_at,
                skill_count: Some(synced.skills.len() as u32),
                conditions: vec![Condition::new(
                    "Synced",
                    true,
                    "Synced",
                    format!(
                        "{} skills at {} ({})",
                        synced.skills.len(),
                        short_commit(&synced.commit),
                        synced.resolved_ref
                    ),
                )],
            };
            if status != prev {
                write_status(&ctx, &obj, &status).await?;
            }
            Ok(Action::requeue(interval))
        }
        Err(e) => {
            let status = SharedSkillsetStatus {
                observed_generation: obj.meta().generation,
                resolved_ref: prev.resolved_ref.clone(),
                resolved_commit: prev.resolved_commit.clone(),
                last_checked_at: Some(now),
                last_synced_at: prev.last_synced_at.clone(),
                skill_count: prev.skill_count,
                conditions: vec![Condition::new("Synced", false, e.reason, e.message.clone())],
            };
            if status != prev {
                write_status(&ctx, &obj, &status).await?;
            }
            warn!(skillset = %name, reason = e.reason, message = %e.message, "skillset sync failed");
            Ok(Action::requeue(interval.min(RETRY_MAX)))
        }
    }
}

fn synced_of(status: &SharedSkillsetStatus) -> Option<bool> {
    status
        .conditions
        .iter()
        .find(|c| c.type_ == "Synced")
        .map(|c| c.status == "True")
}

fn short_commit(c: &str) -> &str {
    &c[..c.len().min(12)]
}

async fn write_status(
    ctx: &Ctx,
    set: &SharedSkillset,
    status: &SharedSkillsetStatus,
) -> Result<(), Error> {
    let body = serde_json::json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1",
        "kind": "SharedSkillset",
        "status": status,
    });
    Api::<SharedSkillset>::namespaced(ctx.client.clone(), &ctx.config.system_namespace)
        .patch_status(&set.name_any(), &ssa(), &Patch::Apply(body))
        .await?;
    Ok(())
}

async fn delete_ignore_404(api: &Api<ConfigMap>, name: &str) -> Result<(), Error> {
    match api.delete(name, &DeleteParams::default()).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn cache_matches(existing: Option<&ConfigMap>, json: &str, owner: &SharedSkillset) -> bool {
    let Some(cm) = existing else {
        return false;
    };
    let data_ok = cm
        .data
        .as_ref()
        .and_then(|d| d.get(CACHE_KEY))
        .is_some_and(|v| v == json);
    let label_ok = cm.labels().get(CACHE_LABEL).is_some_and(|v| v == "true");
    let uid = owner.meta().uid.as_deref();
    let owner_ok = cm.metadata.owner_references.as_ref().is_some_and(|refs| {
        refs.iter()
            .any(|r| r.kind == "SharedSkillset" && Some(r.uid.as_str()) == uid)
    });
    data_ok && label_ok && owner_ok
}

fn cache_configmap(set: &str, ns: &str, json: &str, owner: &SharedSkillset) -> ConfigMap {
    ConfigMap {
        metadata: ObjectMeta {
            name: Some(ss::cache_name(set)),
            namespace: Some(ns.into()),
            labels: Some(BTreeMap::from([
                (CACHE_LABEL.into(), "true".into()),
                ("app.kubernetes.io/managed-by".into(), MANAGER.into()),
            ])),
            owner_references: owner.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        data: Some(BTreeMap::from([(CACHE_KEY.into(), json.into())])),
        ..Default::default()
    }
}

struct Synced {
    resolved_ref: String,
    commit: String,
    skills: BTreeMap<String, String>,
}

async fn sync(ctx: &Ctx, git: &GitSource) -> Result<Synced, SyncError> {
    if let Err(e) = ss::validate_source(git) {
        return Err(SyncError {
            reason: "InvalidSpec",
            message: e,
        });
    }
    let auth_header = auth_header(ctx, git).await?;
    let dir = tempfile::Builder::new()
        .prefix("fleet-skillset-")
        .tempdir()
        .map_err(|e| SyncError::fetch(format!("temp dir: {e}")))?;
    let repo = dir.path().join("repo");
    let (resolved_ref, commit) = fetch_git(git, auth_header.as_deref(), dir.path(), &repo).await?;
    let skills = collect_skills(&repo, &git.path)?;
    let json_len = serde_json::to_string(&skills)
        .map_err(|e| SyncError::content(e.to_string()))?
        .len();
    if json_len > MAX_GIT_SKILLSET_BYTES {
        return Err(SyncError::too_large(format!(
            "resolved skills are {json_len} bytes; the limit is {MAX_GIT_SKILLSET_BYTES} bytes"
        )));
    }
    Ok(Synced {
        resolved_ref,
        commit,
        skills,
    })
}

async fn auth_header(ctx: &Ctx, git: &GitSource) -> Result<Option<String>, SyncError> {
    let Some(auth) = &git.auth else {
        return Ok(None);
    };
    let secret = Api::<Secret>::namespaced(ctx.client.clone(), &ctx.config.system_namespace)
        .get_opt(&auth.secret_ref.name)
        .await
        .map_err(|e| SyncError::auth(format!("reading auth Secret: {e}")))?
        .ok_or_else(|| {
            SyncError::auth(format!(
                "auth Secret {} not found in {}",
                auth.secret_ref.name, ctx.config.system_namespace
            ))
        })?;
    let mut data = BTreeMap::new();
    if let Some(d) = secret.data {
        for (k, v) in d {
            data.insert(k, String::from_utf8_lossy(&v.0).into_owned());
        }
    }
    if let Some(d) = secret.string_data {
        for (k, v) in d {
            data.insert(k, v);
        }
    }
    parse_auth_header(&data).map(Some).map_err(SyncError::auth)
}

/// Builds the HTTP Authorization header from an auth Secret's keys.
pub fn parse_auth_header(data: &BTreeMap<String, String>) -> Result<String, String> {
    let get = |key: &str| data.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
    let bearer = get(GIT_AUTH_BEARER);
    let password = get(GIT_AUTH_PASSWORD);
    let username = get(GIT_AUTH_USERNAME);
    let clean = |v: &str| !v.chars().any(|c| c.is_control() || c == '\r' || c == '\n');
    if bearer.is_some_and(|v| !clean(v))
        || password.is_some_and(|v| !clean(v))
        || username.is_some_and(|v| !clean(v) || v.contains(':'))
    {
        return Err(
            "the auth Secret contains invalid control characters or ':' in username".into(),
        );
    }
    match (bearer, password) {
        (Some(_), Some(_)) => Err(
            "the auth Secret must set either `bearer` or `username`+`password`, not both".into(),
        ),
        (Some(token), None) => Ok(format!("Authorization: Bearer {token}")),
        (None, Some(password)) => {
            let username = username.ok_or("the auth Secret is missing `username`")?;
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
            Ok(format!("Authorization: Basic {encoded}"))
        }
        (None, None) => Err("the auth Secret needs `bearer` or `username` and `password`".into()),
    }
}

/// Origin prefix used to scope git's `http.<url>.extraHeader` to the configured host.
fn origin_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split('/').next()?;
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(format!("https://{host}/"))
}

fn git_env(auth_header: Option<&str>, url: &str, home: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("HOME".into(), home.display().to_string()),
        ("LC_ALL".into(), "C".into()),
    ];
    if let Some(header) = auth_header
        && let Some(origin) = origin_of(url)
    {
        env.push(("GIT_CONFIG_COUNT".into(), "1".into()));
        env.push((
            "GIT_CONFIG_KEY_0".into(),
            format!("http.{origin}.extraHeader"),
        ));
        env.push(("GIT_CONFIG_VALUE_0".into(), header.into()));
    }
    env
}

async fn run_git(
    cwd: Option<&Path>,
    args: &[&str],
    envs: &[(String, String)],
) -> Result<String, SyncError> {
    let mut cmd = tokio::process::Command::new("git");
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    cmd.args(args);
    cmd.env_clear();
    // Keep only basic process environment; TLS certificates come from the standard locations or
    // SSL_CERT_FILE (the chart's caBundle), which git/libcurl reads from the environment.
    for key in [
        "PATH",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
        "GIT_SSL_CAINFO",
        "NIX_SSL_CERT_FILE",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "TZ",
    ] {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| SyncError::fetch("git command timed out"))?
        .map_err(|e| SyncError::fetch(format!("running git: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.lines().rev().take(3).collect::<Vec<_>>().join("; ");
        Err(SyncError::fetch(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            err.chars().take(400).collect::<String>()
        )))
    }
}

async fn fetch_git(
    git: &GitSource,
    auth_header: Option<&str>,
    home: &Path,
    repo: &Path,
) -> Result<(String, String), SyncError> {
    let envs = git_env(auth_header, &git.url, home);
    std::fs::create_dir_all(repo).map_err(|e| SyncError::fetch(format!("temp repo: {e}")))?;
    let init = run_git(Some(repo), &["init", "--quiet"], &envs).await?;
    let _ = init;
    run_git(Some(repo), &["remote", "add", "origin", &git.url], &envs).await?;
    let wanted = git.git_ref.trim();
    let resolved_ref = if wanted.is_empty() {
        // The default branch of the remote (best effort; `HEAD` works for the fetch regardless).
        let out = run_git(
            Some(repo),
            &["ls-remote", "--symref", &git.url, "HEAD"],
            &envs,
        )
        .await
        .unwrap_or_default();
        out.lines()
            .find_map(|l| {
                let rest = l.strip_prefix("ref: ")?;
                let target = rest.split_whitespace().next()?;
                Some(
                    target
                        .strip_prefix("refs/heads/")
                        .unwrap_or(target)
                        .to_string(),
                )
            })
            .unwrap_or_else(|| "HEAD".into())
    } else {
        wanted.to_string()
    };
    let fetch_ref = if wanted.is_empty() { "HEAD" } else { wanted };
    let fetch_args = [
        "fetch",
        "--depth",
        "1",
        "--no-tags",
        "--quiet",
        "origin",
        fetch_ref,
    ];
    run_git(Some(repo), &fetch_args, &envs)
        .await
        .map_err(|e| SyncError {
            reason: "FetchFailed",
            message: e.message,
        })?;
    run_git(
        Some(repo),
        &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
        &envs,
    )
    .await?;
    let commit = run_git(Some(repo), &["rev-parse", "HEAD"], &envs)
        .await?
        .trim()
        .to_string();
    Ok((resolved_ref, commit))
}

fn collect_skills(repo: &Path, sub: &str) -> Result<BTreeMap<String, String>, SyncError> {
    let trimmed = sub.trim().trim_matches('/');
    let base: PathBuf = if trimmed.is_empty() {
        repo.to_path_buf()
    } else {
        let mut p = repo.to_path_buf();
        for part in trimmed.split('/').filter(|p| !p.is_empty() && *p != ".") {
            p.push(part);
        }
        p
    };
    let meta = std::fs::symlink_metadata(&base)
        .map_err(|e| SyncError::content(format!("path `{trimmed}`: {e}")))?;
    if !meta.is_dir() {
        return Err(SyncError::content(format!(
            "path `{trimmed}` is not a directory in the repository"
        )));
    }
    let mut out = BTreeMap::new();
    let mut entries = 0usize;
    walk_dir(&base, &base, &mut out, &mut entries)?;
    if out.is_empty() {
        return Err(SyncError::content(format!(
            "no markdown skills found in `{}`",
            if trimmed.is_empty() { "." } else { trimmed }
        )));
    }
    ss::validate_skills(&out).map_err(SyncError::content)?;
    Ok(out)
}

fn walk_dir(
    base: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, String>,
    entries: &mut usize,
) -> Result<(), SyncError> {
    let rd = std::fs::read_dir(dir)
        .map_err(|e| SyncError::content(format!("reading {}: {e}", dir.display())))?;
    let mut children: Vec<_> = rd
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SyncError::content(format!("reading {}: {e}", dir.display())))?;
    children.sort_by_key(|e| e.file_name());
    for entry in children {
        *entries += 1;
        if *entries > MAX_TREE_ENTRIES {
            return Err(SyncError::content(format!(
                "repository has more than {MAX_TREE_ENTRIES} files"
            )));
        }
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| SyncError::content(format!("reading {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_dir(base, &path, out, entries)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let lower = rel.to_ascii_lowercase();
        if !lower.ends_with(".md") && !lower.ends_with(".markdown") {
            continue;
        }
        if meta.len() as usize > ss::MAX_SKILL_BYTES {
            return Err(SyncError::content(format!(
                "{rel}: a skill may be {} KiB at most",
                ss::MAX_SKILL_BYTES / 1024
            )));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| SyncError::content(format!("{rel}: {e}")))?;
        let Some(skill) = ss::skill_name_from_path(&rel, &text) else {
            return Err(SyncError::content(format!(
                "{rel}: not a valid skill name (use <name>.md or <name>/SKILL.md)"
            )));
        };
        if out.insert(skill.clone(), text).is_some() {
            return Err(SyncError::content(format!(
                "{rel}: duplicate skill name `{skill}`"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_secret_forms() {
        let basic = BTreeMap::from([
            (GIT_AUTH_USERNAME.to_string(), "x-access-token".to_string()),
            (GIT_AUTH_PASSWORD.to_string(), "tok".to_string()),
        ]);
        let h = parse_auth_header(&basic).unwrap();
        assert_eq!(h, "Authorization: Basic eC1hY2Nlc3MtdG9rZW46dG9r");
        let bearer = BTreeMap::from([(GIT_AUTH_BEARER.to_string(), "tok".to_string())]);
        assert_eq!(
            parse_auth_header(&bearer).unwrap(),
            "Authorization: Bearer tok"
        );
        assert!(parse_auth_header(&BTreeMap::new()).is_err());
        let both = BTreeMap::from([
            (GIT_AUTH_BEARER.to_string(), "tok".to_string()),
            (GIT_AUTH_PASSWORD.to_string(), "pw".to_string()),
        ]);
        assert!(parse_auth_header(&both).is_err());
        let no_user = BTreeMap::from([(GIT_AUTH_PASSWORD.to_string(), "pw".to_string())]);
        assert!(parse_auth_header(&no_user).is_err());
        let bad = BTreeMap::from([(GIT_AUTH_BEARER.to_string(), "tok\nX: y".to_string())]);
        assert!(parse_auth_header(&bad).is_err());
        let colon_user = BTreeMap::from([
            (GIT_AUTH_USERNAME.to_string(), "a:b".to_string()),
            (GIT_AUTH_PASSWORD.to_string(), "pw".to_string()),
        ]);
        assert!(parse_auth_header(&colon_user).is_err());
    }

    #[test]
    fn collects_markdown_skills_and_rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("skills/foo")).unwrap();
        std::fs::create_dir_all(dir.path().join("skills/.git")).unwrap();
        std::fs::write(dir.path().join("skills/readme.txt"), "ignored").unwrap();
        std::fs::write(dir.path().join("skills/review.md"), "# Review\n").unwrap();
        std::fs::write(dir.path().join("skills/foo/SKILL.md"), "# Foo\n").unwrap();
        let skills = collect_skills(dir.path(), "skills").unwrap();
        assert_eq!(skills["review"], "# Review\n");
        assert_eq!(skills["foo"], "# Foo\n");
        assert_eq!(skills.len(), 2);

        std::fs::write(dir.path().join("skills/bad name.md"), "x").unwrap();
        assert!(collect_skills(dir.path(), "skills").is_err());
        std::fs::remove_file(dir.path().join("skills/bad name.md")).unwrap();
        std::fs::write(dir.path().join("skills/foo.md"), "dup").unwrap();
        assert!(collect_skills(dir.path(), "skills").is_err());
    }

    #[test]
    fn origin_is_host_scoped() {
        assert_eq!(
            origin_of("https://gitea.example/org/repo.git").as_deref(),
            Some("https://gitea.example/")
        );
        assert_eq!(origin_of("https://user@host/repo"), None);
    }

    #[tokio::test]
    async fn fetches_a_local_repo_by_ref_and_default_branch() {
        let src = tempfile::tempdir().unwrap();
        let repo = src.path().join("skills-repo");
        std::fs::create_dir_all(repo.join("skills")).unwrap();
        std::fs::write(repo.join("skills/review.md"), "# Review\n").unwrap();
        std::fs::write(repo.join("skills/foo.md"), "# Foo\n").unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--quiet", "-b", "main"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(
            std::process::Command::new("git")
                .args(["add", "."])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example",
                    "commit",
                    "--quiet",
                    "-m",
                    "initial",
                ])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let url = format!("file://{}", repo.display());
        let home = tempfile::tempdir().unwrap();
        let git = GitSource {
            url: url.clone(),
            git_ref: "main".into(),
            path: "skills".into(),
            ..Default::default()
        };
        let (ref_name, commit) = fetch_git(&git, None, home.path(), &home.path().join("a"))
            .await
            .unwrap();
        assert_eq!(ref_name, "main");
        assert_eq!(commit.len(), 40);
        let skills = collect_skills(&home.path().join("a"), "skills").unwrap();
        assert_eq!(skills["review"], "# Review\n");
        assert_eq!(skills["foo"], "# Foo\n");

        // empty ref: resolve the remote's default branch
        let default = GitSource {
            url,
            git_ref: String::new(),
            path: "skills".into(),
            ..Default::default()
        };
        let (ref_name, commit2) = fetch_git(&default, None, home.path(), &home.path().join("b"))
            .await
            .unwrap();
        assert_eq!(ref_name, "main");
        assert_eq!(commit2, commit);
    }
}
