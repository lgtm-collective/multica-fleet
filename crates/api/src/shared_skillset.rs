//! `SharedSkillset`: a skill set defined by the admins in `fleet-system` and available read-only
//! to the OIDC groups it lists (empty: everyone), like `McpServer`. A set holds markdown skills
//! either inline (`spec.skills: {name -> content}`) or fetched from a Git repository
//! (`spec.source.git`). The controller resolves the allowed shared sets into the account's
//! `env-profiles` Secret (`shared-skillsets`), where the machine's `agent-env-profile` installs
//! the sets an agent picks; the portal only lists them (no writes).

use std::collections::BTreeMap;
use std::time::Duration;

use kube::{CustomResource, ResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::common::{Condition, LocalRef};

/// Largest skill content, matching the portal editor's limit.
pub const MAX_SKILL_BYTES: usize = 256 * 1024;
/// Most skills in one set, matching the portal's limit.
pub const MAX_SKILLS_PER_SET: usize = 200;
/// Default Git sync interval when `spec.source.git.interval` is omitted.
pub const DEFAULT_GIT_INTERVAL: &str = "1h";
/// Shortest Git sync interval (keeps a typo like `1s` from hammering the remote).
pub const MIN_GIT_INTERVAL_SECS: u64 = 60;
/// Largest resolved Git-sourced set, so it fits into one ConfigMap (1 MiB API limit).
pub const MAX_GIT_SKILLSET_BYTES: usize = 900 * 1024;

/// Auth Secret key holding the HTTP Basic user name.
pub const GIT_AUTH_USERNAME: &str = "username";
/// Auth Secret key holding the HTTP Basic password (a personal access token).
pub const GIT_AUTH_PASSWORD: &str = "password";
/// Auth Secret key holding a bearer token (alternative to username/password).
pub const GIT_AUTH_BEARER: &str = "bearer";

/// Label on resolved Git cache ConfigMaps in `fleet-system`.
pub const CACHE_LABEL: &str = "fleet.multica-community.github.io/shared-skillset-cache";
/// Prefix of resolved Git cache ConfigMap names (`shared-skillset-<set>`).
pub const CACHE_PREFIX: &str = "shared-skillset-";
/// Data key of a cache ConfigMap: JSON map `{skill name: markdown}`.
pub const CACHE_KEY: &str = "skills";

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "SharedSkillset",
    namespaced,
    status = "SharedSkillsetStatus",
    shortname = "fss",
    category = "fleet",
    printcolumn(
        name = "Description",
        type_ = "string",
        json_path = ".spec.description"
    ),
    printcolumn(name = "Groups", type_ = "string", json_path = ".spec.groups"),
    printcolumn(name = "Source", type_ = "string", json_path = ".spec.source.git.url")
)]
#[serde(rename_all = "camelCase")]
pub struct SharedSkillsetSpec {
    /// One line shown to users.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// OIDC groups whose members may use the set; empty: every user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Markdown skills of the set: `<skill name>: <markdown content>`. Mutually exclusive with
    /// `source.git`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skills: BTreeMap<String, String>,
    /// Fetch the skills from a Git repository and keep them up to date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SharedSkillsetSource>,
}

/// Source of a skill set (currently only Git).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SharedSkillsetSource {
    pub git: GitSource,
}

/// A Git repository holding markdown skills.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitSource {
    /// HTTPS Git URL (no credentials in the URL).
    pub url: String,
    /// Branch, tag or commit; empty: the remote's default branch (`HEAD`).
    #[serde(rename = "ref", default, skip_serializing_if = "String::is_empty")]
    pub git_ref: String,
    /// Subdirectory in the repository; empty: the repository root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Sync interval like `1h` or `30m` (default `1h`, minimum `1m`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    /// Optional login for private repositories; empty: public repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<GitAuth>,
}

/// Auth of a Git source. The Secret lives in the system namespace and holds either
/// `username` + `password` (HTTP Basic; password is the token) or `bearer`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitAuth {
    pub secret_ref: LocalRef,
}

/// Observed sync state of a `SharedSkillset`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SharedSkillsetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// Remote ref that was resolved (requested ref, or the default branch).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolved_ref: String,
    /// Commit SHA of the cached content.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolved_commit: String,
    /// RFC 3339 time of the last sync attempt (successful or not).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    /// RFC 3339 time the cached content was last updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
}

/// Set and skill names: a letter or digit first, then letters, digits, `_`, `-`, `.`.
pub fn valid_name(n: &str) -> bool {
    let mut c = n.chars();
    n.len() <= 64
        && c.next().is_some_and(|f| f.is_ascii_alphanumeric())
        && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        && !n.contains("..")
        && !n.ends_with('.')
}

/// Prefix of the names under which a user's own skill sets are offered and stored in agent
/// profiles; keeps them apart from admin-managed `SharedSkillset`s (names starting with it are
/// rejected).
pub const USER_PREFIX: &str = "user-";

/// Name a personal skill set (stored as `name`) goes by in agent profiles and on the machine.
pub fn user_name(name: &str) -> String {
    format!("{USER_PREFIX}{name}")
}

/// Short name of a personal skill set, so that `user-<name>` stays a valid skill set name.
pub fn valid_user_name(n: &str) -> bool {
    n.len() <= 64 - USER_PREFIX.len() && valid_name(n)
}

/// ConfigMap name holding the resolved skills of a Git-backed set.
pub fn cache_name(set: &str) -> String {
    format!("{CACHE_PREFIX}{set}")
}

/// Set name of a cache ConfigMap name.
pub fn set_name_from_cache(name: &str) -> Option<&str> {
    name.strip_prefix(CACHE_PREFIX).filter(|n| !n.is_empty())
}

/// Parses a resolved Git cache ConfigMap into `(set name, skills)`.
pub fn parse_cache(
    cm: &k8s_openapi::api::core::v1::ConfigMap,
) -> Option<(String, BTreeMap<String, String>)> {
    if cm.labels().get(CACHE_LABEL).map(String::as_str) != Some("true") {
        return None;
    }
    let name = cm.metadata.name.as_deref()?;
    let set = set_name_from_cache(name)?.to_string();
    let raw = cm.data.as_ref()?.get(CACHE_KEY)?;
    let skills: BTreeMap<String, String> = serde_json::from_str(raw).ok()?;
    Some((set, skills))
}

/// The Git source of a set, if it is Git-backed.
pub fn git_source(s: &SharedSkillsetSpec) -> Option<&GitSource> {
    s.source.as_ref().map(|src| &src.git)
}

/// Parsed sync interval of a Git source, clamped to at least `MIN_GIT_INTERVAL_SECS` (default
/// `1h`; invalid values were rejected by validation but must not cause hot retry loops).
pub fn git_interval(s: &GitSource) -> Duration {
    s.interval
        .as_deref()
        .and_then(crate::config::parse_duration)
        .filter(|d| d.as_secs() >= MIN_GIT_INTERVAL_SECS)
        .unwrap_or_else(|| {
            crate::config::parse_duration(DEFAULT_GIT_INTERVAL).unwrap_or(Duration::from_secs(3600))
        })
}

fn valid_secret_name(n: &str) -> bool {
    (1..=253).contains(&n.len())
        && n.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

/// Validates a Git source definition (not its fetched content).
pub fn validate_source(s: &GitSource) -> Result<(), String> {
    let url = s.url.trim();
    if url.is_empty() {
        return Err("source.git.url is required".into());
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("source.git.url: only https:// Git URLs are supported".into());
    };
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("source.git.url must not contain whitespace or control characters".into());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err("source.git.url: missing host".into());
    }
    if authority.contains('@') {
        return Err("source.git.url: put credentials in source.git.auth, not in the URL".into());
    }
    if url.len() > 2048 {
        return Err("source.git.url is too long".into());
    }
    let r = s.git_ref.trim();
    if r.len() > 255
        || r.starts_with('-')
        || r.chars().any(|c| c.is_whitespace() || c.is_control())
        || r.contains("..")
        || r.contains("@{")
        || r.ends_with('/')
    {
        return Err("source.git.ref: invalid Git ref".into());
    }
    let path = s.path.trim();
    if path.len() > 1024 || path.contains('\\') || path.chars().any(char::is_control) {
        return Err("source.git.path: invalid path".into());
    }
    if path.split('/').any(|p| p == "..") {
        return Err("source.git.path: `..` is not allowed".into());
    }
    if let Some(interval) = s
        .interval
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let Some(d) = crate::config::parse_duration(interval) else {
            return Err("source.git.interval: use a duration like 30m, 1h or 1d".into());
        };
        if d.as_secs() < MIN_GIT_INTERVAL_SECS {
            return Err(format!(
                "source.git.interval: at least {} seconds",
                MIN_GIT_INTERVAL_SECS
            ));
        }
    }
    if let Some(auth) = &s.auth
        && !valid_secret_name(auth.secret_ref.name.trim())
    {
        return Err("source.git.auth.secretRef: invalid Secret name".into());
    }
    Ok(())
}

/// Validates a set's skill names and sizes.
pub fn validate_skills(skills: &BTreeMap<String, String>) -> Result<(), String> {
    if skills.len() > MAX_SKILLS_PER_SET {
        return Err(format!("at most {MAX_SKILLS_PER_SET} skills per set"));
    }
    for (skill, content) in skills {
        if !valid_name(skill) {
            return Err(format!(
                "skill {skill:?}: letters, digits, `_`, `-` and `.` (at most 64 characters)"
            ));
        }
        if content.len() > MAX_SKILL_BYTES {
            return Err(format!(
                "skill {skill}: a skill may be {} KiB at most",
                MAX_SKILL_BYTES / 1024
            ));
        }
    }
    Ok(())
}

/// Consistency check of the resource; an invalid set is never handed to a machine or shown to
/// users. For a Git source this checks the definition, not whether the content has been fetched.
pub fn validate(name: &str, s: &SharedSkillsetSpec) -> Result<(), String> {
    if !valid_name(name) {
        return Err("name: letters, digits, `_`, `-` and `.` (at most 64 characters)".into());
    }
    if name.starts_with(USER_PREFIX) {
        return Err(format!(
            "name: the prefix `{USER_PREFIX}` is reserved for users' own skill sets"
        ));
    }
    if let Some(git) = git_source(s) {
        if !s.skills.is_empty() {
            return Err("spec.skills and spec.source.git are mutually exclusive".into());
        }
        return validate_source(git);
    }
    validate_skills(&s.skills)
}

/// The content of a set: inline `spec.skills`, or the cached Git skills (`None` when a Git set
/// has not been synced successfully yet).
pub fn skills_of(
    s: &SharedSkillsetSpec,
    cached: Option<&BTreeMap<String, String>>,
) -> Option<BTreeMap<String, String>> {
    if s.source.is_some() {
        cached.cloned()
    } else {
        Some(s.skills.clone())
    }
}

/// Full validation including the content: inline sets use `spec.skills`; Git sets need their
/// cached content.
pub fn validate_with_cache(
    name: &str,
    s: &SharedSkillsetSpec,
    cached: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, String> {
    validate(name, s)?;
    if s.source.is_some() {
        let Some(cached) = cached else {
            return Err("source.git: not synced yet".into());
        };
        validate_skills(cached)?;
        if cached.is_empty() {
            return Err("source.git: no markdown skills found".into());
        }
        Ok(cached.clone())
    } else {
        validate_skills(&s.skills)?;
        Ok(s.skills.clone())
    }
}

/// A user in one of `groups` may use the set (no groups: everyone).
pub fn allowed(s: &SharedSkillsetSpec, groups: &[String]) -> bool {
    s.groups.is_empty() || s.groups.iter().any(|g| groups.contains(g))
}

/// The shared skill sets an account may use, with cached Git content:
/// `{"<set>": {"description": "...", "skills": {"<skill>": "<markdown>"}}}`. `None` when none
/// apply.
pub fn resolve_cached(
    all: &[SharedSkillset],
    cache: &BTreeMap<String, BTreeMap<String, String>>,
    groups: &[String],
) -> Option<Value> {
    let mut out = Map::new();
    let mut list: Vec<_> = all
        .iter()
        .filter(|s| allowed(&s.spec, groups))
        .filter_map(|s| {
            let name = s.name_any();
            let skills = validate_with_cache(&name, &s.spec, cache.get(&name)).ok()?;
            Some((s, skills))
        })
        .collect();
    list.sort_by_key(|(s, _)| s.name_any());
    for (s, skills) in list {
        out.insert(
            s.name_any(),
            json!({
                "description": s.spec.description,
                "skills": skills,
            }),
        );
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// The shared skill sets an account may use (inline sets only; Git sets need [`resolve_cached`]).
pub fn resolve(all: &[SharedSkillset], groups: &[String]) -> Option<Value> {
    resolve_cached(all, &BTreeMap::new(), groups)
}

/// A skill name from a repository or upload path: `foo.md` -> `foo`; a Claude-style
/// `<dir>/SKILL.md` -> `<dir>`. Otherwise fall back to the front matter `name:`.
pub fn skill_name_from_path(path: &str, text: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let parts: Vec<&str> = path
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let base = parts.last()?;
    let lower = base.to_ascii_lowercase();
    let suffix_len = if lower.ends_with(".markdown") {
        9
    } else if lower.ends_with(".md") {
        3
    } else {
        return None;
    };
    let stem = &base[..base.len() - suffix_len];
    if stem.eq_ignore_ascii_case("skill") {
        if parts.len() >= 2 {
            let parent = parts[parts.len() - 2];
            if valid_name(parent) {
                return Some(parent.to_string());
            }
        }
    } else if valid_name(stem) {
        return Some(stem.to_string());
    }
    front_matter_name(text).filter(|n| valid_name(n))
}

fn front_matter_name(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let line = line.trim();
        if line == "---" {
            break;
        }
        if let Some(rest) = line.strip_prefix("name:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'');
            if valid_name(v) {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(name: &str, yaml: &str) -> SharedSkillset {
        SharedSkillset::new(name, serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn validates_names_limits_and_groups() {
        let ok = shared(
            "team",
            "description: Team skills\ngroups: [dev]\nskills:\n  review: |\n    # Review\n  ci.md: ok\n",
        );
        assert_eq!(validate("team", &ok.spec), Ok(()));
        assert!(allowed(&ok.spec, &["dev".into()]));
        assert!(!allowed(&ok.spec, &["ops".into()]));
        assert!(allowed(&shared("open", "skills: {a: b}").spec, &[]));
        let mut bad = ok.spec.clone();
        bad.skills.insert("../x".into(), "x".into());
        assert!(validate("team", &bad).is_err());
        let mut bad = ok.spec.clone();
        bad.skills
            .insert("big".into(), "x".repeat(MAX_SKILL_BYTES + 1));
        assert!(validate("team", &bad).is_err());
        assert!(validate("Bad Name", &ok.spec).is_err());
        assert!(validate("user-team", &ok.spec).is_err());
        assert!(valid_user_name("ops"));
        assert!(!valid_user_name(&"x".repeat(60)));
        assert_eq!(user_name("ops"), "user-ops");
        let mut many = ok.spec.clone();
        many.skills = (0..=MAX_SKILLS_PER_SET)
            .map(|i| (format!("s{i}"), "x".into()))
            .collect();
        assert!(validate("team", &many).is_err());
    }

    #[test]
    fn validates_git_sources_and_interval() {
        let ok = shared(
            "git-set",
            "source:\n  git:\n    url: https://gitea.example/org/skills.git\n    ref: main\n    path: skills\n    interval: 30m\n",
        );
        assert_eq!(validate("git-set", &ok.spec), Ok(()));
        assert_eq!(git_interval(git_source(&ok.spec).unwrap()).as_secs(), 1800);
        let default = shared("d", "source:\n  git:\n    url: https://example/repo.git\n");
        assert_eq!(
            git_interval(git_source(&default.spec).unwrap()).as_secs(),
            3600
        );
        let short = shared(
            "short",
            "source:\n  git:\n    url: https://example/repo.git\n    interval: 10s\n",
        );
        assert!(validate("short", &short.spec).is_err());
        assert_eq!(
            git_interval(git_source(&short.spec).unwrap()).as_secs(),
            3600
        );
        for bad in [
            "source:\n  git:\n    url: http://example/repo.git\n",
            "source:\n  git:\n    url: https://user:pw@example/repo.git\n",
            "source:\n  git:\n    url: https://example/repo.git\n    interval: 10s\n",
            "source:\n  git:\n    url: https://example/repo.git\n    ref: --upload-pack=x\n",
            "source:\n  git:\n    url: https://example/repo.git\n    path: ../x\n",
            "skills: {a: b}\nsource:\n  git:\n    url: https://example/repo.git\n",
            "source:\n  git:\n    url: https://example/repo.git\n    auth:\n      secretRef: {name: 'Bad Name'}\n",
        ] {
            let s = shared("x", bad);
            assert!(validate("x", &s.spec).is_err(), "{bad}");
        }
    }

    #[test]
    fn resolves_only_allowed_valid_sets() {
        let all = [
            shared("team", "groups: [dev]\nskills: {review: '# Review'}"),
            shared("open", "description: Everyone\nskills: {help: '# Help'}"),
            shared("broken", "groups: [dev]\nskills: {'': x}"),
        ];
        let dev = resolve(&all, &["dev".into()]).unwrap();
        assert_eq!(dev["team"]["skills"]["review"], "# Review");
        assert_eq!(dev["open"]["description"], "Everyone");
        assert!(dev.get("broken").is_none());
        let other = resolve(&all, &[]).unwrap();
        assert!(other.get("team").is_none() && other.get("open").is_some());
        let none = resolve(&all[0..1], &[]);
        assert!(none.is_none());
    }

    #[test]
    fn resolves_git_sets_only_with_cached_content() {
        let all = [shared(
            "git-set",
            "description: Git\ngroups: [dev]\nsource:\n  git:\n    url: https://example/repo.git\n",
        )];
        assert!(resolve(&all, &["dev".into()]).is_none());
        let cache = BTreeMap::from([(
            "git-set".to_string(),
            BTreeMap::from([("review".to_string(), "# Review".to_string())]),
        )]);
        let dev = resolve_cached(&all, &cache, &["dev".into()]).unwrap();
        assert_eq!(dev["git-set"]["skills"]["review"], "# Review");
        assert!(resolve_cached(&all, &cache, &[]).is_none());
    }

    #[test]
    fn skill_names_follow_upload_conventions() {
        assert_eq!(skill_name_from_path("foo.md", ""), Some("foo".to_string()));
        assert_eq!(
            skill_name_from_path("my-skill/SKILL.md", ""),
            Some("my-skill".to_string())
        );
        assert_eq!(
            skill_name_from_path("SKILL.md", "---\nname: from-matter\n---\n# x"),
            Some("from-matter".to_string())
        );
        assert_eq!(skill_name_from_path("notes.txt", ""), None);
        assert_eq!(
            skill_name_from_path("SKILL.md", "---\nname: bad name\n---\n"),
            None
        );
    }
}
