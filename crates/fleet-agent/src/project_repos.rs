//! Project repositories before a task CLI starts: every git repository resource of the task's
//! project (Multica's `github_repo` type covers any git host: GitHub, GitLab, Gitea, Forgejo, …)
//! is registered in the workspace repository registry (`multica repo add`) if missing and checked
//! out into the task workdir (`multica repo checkout`) if not already there.
//!
//! Called from `fleet-agent env-profile` for real tasks (never probes), after the task's profiles
//! are applied and the `multica` shim is wired so checkouts borrow the task's own git credential.
//! Best effort: warnings only, the task always starts.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::env_profile::{info, warn};
use crate::git_grant::RepoKey;
use crate::profiles::EnvMap;

const RESOURCES: &str = ".multica/project/resources.json";

fn looks_like_git_url(url: &str) -> bool {
    let u = url.trim();
    u.starts_with("https://")
        || u.starts_with("http://")
        || u.starts_with("ssh://")
        || u.starts_with("git://")
        || (u.contains('@') && u.contains(':') && !u.contains(char::is_whitespace))
}

fn is_git_repo_resource(resource: &serde_json::Value, url: &str) -> bool {
    let kind = resource["resource_type"].as_str().unwrap_or_default();
    if kind == "local_directory" {
        return false;
    }
    let repo_kind = kind == "github_repo"
        || kind == "git_repo"
        || kind == "gitlab_repo"
        || kind == "gitea_repo"
        || kind == "forgejo_repo"
        || kind == "bitbucket_repo"
        || kind.ends_with("_repo")
        || kind.contains("repository");
    repo_kind && looks_like_git_url(url)
}

/// Repository URLs from `.multica/project/resources.json` (git repository resources, in order).
pub fn project_repo_urls(workdir: &Path) -> Vec<String> {
    let path = workdir.join(RESOURCES);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        warn(&format!("{}: not valid JSON", path.display()));
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for r in doc["resources"].as_array().into_iter().flatten() {
        let Some(url) = r["resource_ref"]["url"].as_str().map(str::trim) else {
            continue;
        };
        if !is_git_repo_resource(r, url) || out.iter().any(|u| same_repo(u, url)) {
            continue;
        }
        out.push(url.to_string());
    }
    out
}

fn canonical(url: &str) -> String {
    let raw = url.trim().trim_end_matches('/');
    if let Some(k) = RepoKey::from_url(raw) {
        return format!("{}://{}/{}", k.protocol, k.host, k.path);
    }
    raw.strip_suffix(".git").unwrap_or(raw).to_string()
}

/// Whether two repository URLs name the same remote (http(s) normalised; others ignore `.git`).
pub fn same_repo(a: &str, b: &str) -> bool {
    canonical(a) == canonical(b)
}

fn cli(env: &EnvMap, cwd: &Path, args: &[&str]) -> Result<Output, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current executable: {e}"))?;
    Command::new(exe)
        .arg("multica-cli")
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .output()
        .map_err(|e| format!("running multica {}: {e}", args.join(" ")))
}

fn image_error(out: &Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr);
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut s: String = line.chars().take(300).collect();
    if s.is_empty() {
        s = format!("exit {}", out.status);
    }
    s
}

fn list_urls(out: &Output) -> Option<Vec<String>> {
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["url"].as_str().map(str::trim).filter(|u| !u.is_empty()))
            .map(String::from)
            .collect(),
    )
}

pub(crate) fn origin_of(env: &EnvMap, dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "--get", "remote.origin.url"])
        .env_clear()
        .envs(env)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Daemon-managed task workdirs live under the daemon's workspaces root. `local_directory`
/// projects run in the user's own folder; do not clone project repos into it.
fn managed_workdir(env: &EnvMap, workdir: &Path) -> bool {
    let root = env
        .get("MULTICA_TASK_WORKSPACES_ROOT")
        .or_else(|| env.get("MULTICA_WORKSPACES_ROOT"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("/data/workspaces");
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
    let dir = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    dir.starts_with(&root)
}

/// Whether `url` is already checked out in the task workdir (the workdir itself or a direct child).
pub fn checkout_present(env: &EnvMap, workdir: &Path, url: &str) -> bool {
    let mut dirs: Vec<PathBuf> = vec![workdir.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(workdir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            {
                continue;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && p.join(".git").exists() {
                dirs.push(p);
            }
        }
    }
    dirs.into_iter().any(|d| {
        if !d.join(".git").exists() {
            return false;
        }
        origin_of(env, &d).is_some_and(|got| same_repo(&got, url))
    })
}

/// Ensures the task project's `github_repo` resources are registered and checked out before the
/// CLI starts. Skips repos already in the workspace registry and already checked out here.
pub fn sync(env: &EnvMap) {
    if !env.get("MULTICA_TASK_ID").is_some_and(|s| !s.is_empty()) {
        return;
    }
    let workdir = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            warn(&format!(
                "project repos: cannot read working directory: {e}"
            ));
            return;
        }
    };
    let urls = project_repo_urls(&workdir);
    if urls.is_empty() {
        return;
    }

    let existing = match cli(env, &workdir, &["repo", "list", "--output", "json"]) {
        Ok(out) => match list_urls(&out) {
            Some(list) => list,
            None => {
                warn(&format!(
                    "project repos: cannot list workspace repositories: {}",
                    image_error(&out)
                ));
                Vec::new()
            }
        },
        Err(e) => {
            warn(&format!("project repos: {e}"));
            Vec::new()
        }
    };
    let missing: Vec<&str> = urls
        .iter()
        .map(String::as_str)
        .filter(|u| !existing.iter().any(|e| same_repo(e, u)))
        .collect();
    if !missing.is_empty() {
        let mut args = vec!["repo", "add"];
        args.extend(missing.iter().copied());
        args.extend(["--output", "json"]);
        match cli(env, &workdir, &args) {
            Ok(out) if out.status.success() => {
                info(&format!(
                    "project repos: added {} to the workspace registry",
                    missing.len()
                ));
            }
            Ok(out) => warn(&format!(
                "project repos: repo add failed: {}",
                image_error(&out)
            )),
            Err(e) => warn(&format!("project repos: {e}")),
        }
    }

    if !managed_workdir(env, &workdir) {
        return;
    }
    let mut checked = 0usize;
    for url in &urls {
        if checkout_present(env, &workdir, url) {
            continue;
        }
        match cli(env, &workdir, &["repo", "checkout", url]) {
            Ok(out) if out.status.success() => checked += 1,
            Ok(out) => warn(&format!(
                "project repos: checkout failed for {url}: {}",
                image_error(&out)
            )),
            Err(e) => warn(&format!("project repos: checkout {url}: {e}")),
        }
    }
    if checked > 0 {
        info(&format!(
            "project repos: checked out {checked} repositor{}",
            if checked == 1 { "y" } else { "ies" }
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_pairs(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn reads_github_repo_resources_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".multica/project")).unwrap();
        std::fs::write(
            dir.path().join(RESOURCES),
            r#"{
              "project_id": "p1",
              "resources": [
                {"resource_type":"local_directory","resource_ref":{"local_path":"/x"}},
                {"resource_type":"github_repo","resource_ref":{"url":"https://github.com/org/a.git","ref":"main"}},
                {"resource_type":"github_repo","resource_ref":{"url":"https://github.com/org/a"}},
                {"resource_type":"github_repo","resource_ref":{"url":"https://gitlab.example.com/team/b.git"}},
                {"resource_type":"gitea_repo","resource_ref":{"url":"https://gitea.example.com/org/c"}},
                {"resource_type":"forgejo_repo","resource_ref":{"url":"git@git.example.com:org/d.git"}},
                {"resource_type":"docs","resource_ref":{"url":"https://docs.example.com/x"}}
              ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            project_repo_urls(dir.path()),
            [
                "https://github.com/org/a.git",
                "https://gitlab.example.com/team/b.git",
                "https://gitea.example.com/org/c",
                "git@git.example.com:org/d.git"
            ]
        );
        let none = tempfile::tempdir().unwrap();
        assert!(project_repo_urls(none.path()).is_empty());
    }

    #[test]
    fn same_repo_normalizes_http_variants() {
        assert!(same_repo(
            "https://GitHub.com/org/repo.git/",
            "https://github.com/org/repo"
        ));
        assert!(same_repo(
            "https://user@github.com:443/org/repo.git",
            "https://github.com/org/repo"
        ));
        assert!(!same_repo(
            "https://github.com/org/a",
            "https://github.com/org/b"
        ));
        assert!(same_repo(
            "git@github.com:org/repo.git",
            "git@github.com:org/repo"
        ));
    }

    #[test]
    fn only_managed_workdirs_get_checkouts() {
        let root = tempfile::tempdir().unwrap();
        let task = root.path().join("ws/task/workdir");
        let local = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(&task).unwrap();
        let env = env_pairs(&[(
            "MULTICA_TASK_WORKSPACES_ROOT",
            root.path().to_str().unwrap(),
        )]);
        assert!(managed_workdir(&env, &task));
        assert!(!managed_workdir(&env, local.path()));
    }

    #[test]
    fn detects_existing_checkout_by_origin() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("repo");
        std::fs::create_dir_all(&child).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&child)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["remote", "add", "origin", "https://github.com/org/repo.git"])
                .current_dir(&child)
                .status()
                .unwrap()
                .success()
        );
        let env = env_pairs(&[("PATH", &std::env::var("PATH").unwrap_or_default())]);
        assert!(checkout_present(
            &env,
            dir.path(),
            "https://github.com/org/repo"
        ));
        assert!(!checkout_present(
            &env,
            dir.path(),
            "https://github.com/org/other"
        ));
    }
}
