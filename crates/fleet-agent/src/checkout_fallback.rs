//! Clone fallback for `multica repo checkout` runs that someone other than the runtime owner
//! started (HOME-103).
//!
//! The stock daemon refuses a checkout when the repository is not connected to the workspace GitHub
//! App and the task was not triggered by the local runtime owner ("git checkout blocked: ... not
//! triggered by the local runtime owner"). On a multica-fleet machine a shared agent always runs
//! with its **owner's** agent profiles, whoever triggers it, so the git credential in the task
//! environment is the one the owner configured for that agent. Unless the agent profile sets
//! `AGENT_GIT_CLONE_FALLBACK=off` (on by default), the `fleet-agent multica-cli` wrapper answers exactly
//! that refusal by cloning the repository itself, in the task environment, into the place the
//! daemon would have used and on a branch named like the daemon's (`agent/<agent>/<task suffix>`).
//!
//! Anyone the agent is shared with can then make it clone and push with that credential: give the
//! agent a token limited to the repositories it should reach.
//!
//! What the fallback does not do: no bare repo cache (a plain clone), no sparse checkout, no
//! `--fresh` (an existing checkout of the same remote is only fetched, never reset), only http(s)
//! URLs (the wrapper ignores other checkouts).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::profiles::EnvMap;
use crate::project_repos::{origin_of, same_repo};

/// The part of the daemon's refusal the wrapper reacts to.
pub const REFUSAL: &str = "not triggered by the local runtime owner";
/// Agent profile variable that turns the fallback off (`off`/`0`/`false`/`no`); on by default.
pub const SWITCH: &str = "AGENT_GIT_CLONE_FALLBACK";

pub fn enabled(env: &EnvMap) -> bool {
    !matches!(
        env.get(SWITCH)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("off" | "0" | "false" | "no")
    )
}

/// The flags of `repo checkout` the fallback honours.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub git_ref: Option<String>,
    pub fresh: bool,
}

pub fn parse_options(args: &[String]) -> Options {
    let mut out = Options::default();
    let Some(pos) = args
        .windows(2)
        .position(|w| w[0] == "repo" && w[1] == "checkout")
    else {
        return out;
    };
    let mut it = args[pos + 2..].iter();
    while let Some(a) = it.next() {
        if a == "--ref" {
            out.git_ref = it.next().cloned();
        } else if let Some(v) = a.strip_prefix("--ref=") {
            out.git_ref = Some(v.to_string());
        } else if a == "--fresh" || a == "--fresh=true" {
            out.fresh = true;
        }
    }
    out.git_ref = out.git_ref.filter(|r| !r.trim().is_empty());
    out
}

/// `agent/<agent slug>/<last 12 hex digits of the task id>`, the daemon's scheme.
pub fn branch_name(agent: &str, task: &str) -> String {
    let mut slug: String = agent
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "agent" } else { slug };
    let hex: String = task.chars().filter(char::is_ascii_hexdigit).collect();
    let suffix = &hex[hex.len().saturating_sub(12)..];
    let suffix = if suffix.is_empty() { "task" } else { suffix };
    format!("agent/{slug}/{}", suffix.to_ascii_lowercase())
}

/// The directory name of a checkout: the last path segment without `.git`.
pub fn repo_dir_name(url: &str) -> Option<String> {
    let path = url.trim().split(['?', '#']).next().unwrap_or_default();
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['\\', '\0', ':'])
        && !name.contains("://");
    ok.then(|| name.to_string())
}

fn git(env: &EnvMap, dir: Option<&Path>) -> Command {
    let mut c = Command::new("git");
    if let Some(d) = dir {
        c.arg("-C").arg(d);
    }
    c.env_clear()
        .envs(env)
        .env("GIT_TERMINAL_PROMPT", "0")
        // the daemon-side grant helper (if this task shares the runner's git config) answers nothing
        .env("FLEET_GIT_GRANT_INNER", "1")
        .stdin(Stdio::null());
    c
}

fn run(c: &mut Command, what: &str) -> Result<(), String> {
    // git's own progress/errors go to the caller's stderr; stdout stays for the checkout path
    let st = c
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("{what}: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{what} failed ({st})"))
    }
}

fn verify(env: &EnvMap, dir: &Path, rev: &str) -> bool {
    git(env, Some(dir))
        .args(["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn toplevel(env: &EnvMap, dir: &Path) -> Option<PathBuf> {
    let out = git(env, Some(dir))
        .args(["rev-parse", "--show-toplevel"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then(|| s.into())
}

/// Where the checkout goes: the enclosing checkout of the same remote, else `<cwd>/<repo name>`.
pub fn target_dir(env: &EnvMap, cwd: &Path, url: &str) -> Result<PathBuf, String> {
    if let Some(top) = toplevel(env, cwd)
        && origin_of(env, &top).is_some_and(|o| same_repo(&o, url))
    {
        return Ok(top);
    }
    let name = repo_dir_name(url).ok_or_else(|| format!("no repository name in {url}"))?;
    Ok(cwd.join(name))
}

/// Result of a fallback checkout.
#[derive(Debug, PartialEq, Eq)]
pub struct Checkout {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub kept: bool,
}

/// Clones `url` (or fetches an existing checkout of it) below `cwd` with the git credential of
/// `env`, the task's environment.
pub fn checkout(
    env: &EnvMap,
    cwd: &Path,
    url: &str,
    opts: &Options,
    branch: &str,
) -> Result<Checkout, String> {
    let target = target_dir(env, cwd, url)?;
    if target.exists() {
        let is_same = origin_of(env, &target).is_some_and(|o| same_repo(&o, url))
            && toplevel(env, &target).as_deref() == Some(target.as_path());
        if !is_same {
            return Err(format!(
                "{} exists and is not a checkout of {url}",
                target.display()
            ));
        }
        if opts.fresh {
            eprintln!(
                "multica (fleet-agent): --fresh is not supported by the clone fallback; keeping {}",
                target.display()
            );
        }
        run(
            git(env, Some(&target)).args(["fetch", "--quiet", "origin"]),
            "git fetch",
        )?;
        return Ok(Checkout {
            path: target,
            branch: None,
            kept: true,
        });
    }
    let result = clone_new(env, &target, url, opts, branch);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&target);
    }
    result
}

fn clone_new(
    env: &EnvMap,
    target: &Path,
    url: &str,
    opts: &Options,
    branch: &str,
) -> Result<Checkout, String> {
    let mut c = git(env, None);
    c.args(["clone", "--quiet", "--no-checkout", "--", url])
        .arg(target);
    run(&mut c, "git clone")?;
    let start = match &opts.git_ref {
        None => "origin/HEAD".to_string(),
        Some(r) if verify(env, target, &format!("refs/remotes/origin/{r}")) => {
            format!("origin/{r}")
        }
        Some(r) if verify(env, target, r) => r.clone(),
        Some(r) if r.starts_with('-') => return Err(format!("invalid --ref {r}")),
        Some(r) => {
            run(
                git(env, Some(target)).args(["fetch", "--quiet", "origin", r]),
                &format!("git fetch {r}"),
            )?;
            "FETCH_HEAD".to_string()
        }
    };
    if !verify(env, target, &start) {
        return Err(format!("{url}: nothing to check out at {start}"));
    }
    run(
        git(env, Some(target)).args(["checkout", "--quiet", "-B", branch, &start]),
        "git checkout",
    )?;
    Ok(Checkout {
        path: target.to_path_buf(),
        branch: Some(branch.to_string()),
        kept: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn env() -> EnvMap {
        let mut e: EnvMap = EnvMap::new();
        for k in ["PATH", "HOME"] {
            if let Ok(v) = std::env::var(k) {
                e.insert(k.into(), v);
            }
        }
        for (k, v) in [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@t"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@t"),
        ] {
            e.insert(k.into(), v.into());
        }
        e
    }

    #[test]
    fn switch_is_on_by_default() {
        let mut e = EnvMap::new();
        assert!(enabled(&e));
        for v in ["on", "1", "TRUE", " yes ", ""] {
            e.insert(SWITCH.into(), v.into());
            assert!(enabled(&e), "{v:?}");
        }
        for v in ["off", "0", "FALSE", " no "] {
            e.insert(SWITCH.into(), v.into());
            assert!(!enabled(&e), "{v:?}");
        }
    }

    #[test]
    fn parses_checkout_flags() {
        assert_eq!(
            parse_options(&a(&[
                "repo",
                "checkout",
                "https://h/r/x",
                "--ref",
                "dev",
                "--fresh"
            ])),
            Options {
                git_ref: Some("dev".into()),
                fresh: true
            }
        );
        assert_eq!(
            parse_options(&a(&["repo", "checkout", "--ref=v1", "https://h/r/x"])).git_ref,
            Some("v1".into())
        );
        assert_eq!(
            parse_options(&a(&["repo", "checkout", "https://h/r/x"])),
            Options::default()
        );
    }

    #[test]
    fn names_branch_and_dir_like_the_daemon() {
        assert_eq!(
            branch_name("opus", "01a2a3b2-307a-72a7-8030-bb78d806fc2f"),
            "agent/opus/bb78d806fc2f"
        );
        assert_eq!(branch_name(" My Agent! ", "abc"), "agent/my-agent/abc");
        assert_eq!(branch_name("", ""), "agent/agent/task");
        assert_eq!(
            repo_dir_name("https://github.com/o/multica-fleet.git/").as_deref(),
            Some("multica-fleet")
        );
        assert_eq!(repo_dir_name("https://h/o/x?y=1").as_deref(), Some("x"));
        assert_eq!(repo_dir_name("https://h/o/.."), None);
    }

    fn bare_repo(dir: &Path, e: &EnvMap) -> String {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["commit", "-q", "--allow-empty", "-m", "one"],
            vec!["branch", "dev"],
            vec!["commit", "-q", "--allow-empty", "-m", "two"],
        ] {
            assert!(git(e, Some(&src)).args(&args).status().unwrap().success());
        }
        let bare = dir.join("remote").join("proj.git");
        assert!(
            git(e, None)
                .args(["clone", "-q", "--bare"])
                .arg(&src)
                .arg(&bare)
                .status()
                .unwrap()
                .success()
        );
        bare.to_string_lossy().into_owned()
    }

    fn head(e: &EnvMap, dir: &Path, rev: &str) -> String {
        let out = git(e, Some(dir)).args(["rev-parse", rev]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn clones_onto_task_branch_then_keeps() {
        let tmp = tempfile::tempdir().unwrap();
        let e = env();
        let url = bare_repo(tmp.path(), &e);
        let work = tmp.path().join("workdir");
        std::fs::create_dir_all(&work).unwrap();
        let got = checkout(&e, &work, &url, &Options::default(), "agent/a/123").unwrap();
        assert_eq!(got.path, work.join("proj"));
        assert_eq!(got.branch.as_deref(), Some("agent/a/123"));
        assert!(!got.kept);
        assert_eq!(
            head(&e, &got.path, "HEAD"),
            head(&e, &got.path, "origin/main")
        );
        let current = git(&e, Some(&got.path))
            .args(["branch", "--show-current"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&current.stdout).trim(),
            "agent/a/123"
        );
        // again, from the workdir or from inside the checkout: kept, only fetched
        for cwd in [work.clone(), got.path.clone()] {
            let again = checkout(&e, &cwd, &url, &Options::default(), "agent/a/456").unwrap();
            assert!(again.kept);
            assert_eq!(again.path, work.join("proj"));
        }
        // --ref picks a remote branch
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let opts = Options {
            git_ref: Some("dev".into()),
            fresh: false,
        };
        let dev = checkout(&e, &other, &url, &opts, "agent/a/789").unwrap();
        assert_eq!(
            head(&e, &dev.path, "HEAD"),
            head(&e, &dev.path, "origin/dev")
        );
    }

    #[test]
    fn refuses_foreign_directory_and_cleans_failed_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let e = env();
        let url = bare_repo(tmp.path(), &e);
        let work = tmp.path().join("workdir");
        std::fs::create_dir_all(work.join("proj")).unwrap();
        let err = checkout(&e, &work, &url, &Options::default(), "agent/a/1").unwrap_err();
        assert!(err.contains("is not a checkout of"), "{err}");
        let empty = tmp.path().join("w2");
        std::fs::create_dir_all(&empty).unwrap();
        let opts = Options {
            git_ref: Some("no-such-ref".into()),
            fresh: false,
        };
        assert!(checkout(&e, &empty, &url, &opts, "agent/a/1").is_err());
        assert!(!empty.join("proj").exists());
    }
}
