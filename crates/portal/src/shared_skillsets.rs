//! Read-only views of admin-defined `SharedSkillset` resources (system namespace). The portal never
//! writes them: users see the sets their OIDC groups allow (admins also see invalid/unavailable
//! ones), can read their markdown skills on the Skills page and pick them in agent profiles.
//! Git-backed sets read their resolved skills from the controller's cache ConfigMaps.

use std::collections::BTreeMap;

use api::SharedSkillset;
use api::shared_skillset;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::ListParams;
use kube::{Api, ResourceExt};

use crate::AppState;

/// One markdown skill of a shared skill set.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedSkillView {
    pub name: String,
    pub content: String,
}

/// Where a shared set comes from and how its last sync went.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedSkillsetSourceView {
    pub url: String,
    pub git_ref: String,
    pub path: String,
    pub interval: String,
    /// A login Secret is configured (the Secret name is never shown).
    pub auth: bool,
    pub resolved_ref: String,
    pub resolved_commit: String,
    pub last_checked_at: String,
    pub last_synced_at: String,
    /// Last sync succeeded.
    pub synced: bool,
    /// Last sync failed.
    pub failed: bool,
    /// Human-readable status line for the Skills page.
    pub status: String,
}

/// A shared skill set as the pages show it.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedSkillsetView {
    pub name: String,
    pub description: String,
    pub groups: Vec<String>,
    pub skills: Vec<SharedSkillView>,
    /// The viewer's groups allow it and the resource is valid and (for Git) synced.
    pub available: bool,
    pub valid: Result<(), String>,
    pub source: Option<SharedSkillsetSourceView>,
}

/// All shared sets plus their resolved Git content (`<set> -> {skill: markdown}`).
#[derive(Clone, Debug, Default)]
pub struct SharedSkillsets {
    pub sets: Vec<SharedSkillset>,
    pub cache: BTreeMap<String, BTreeMap<String, String>>,
}

impl SharedSkillsets {
    pub fn from_sets(mut sets: Vec<SharedSkillset>) -> Self {
        sets.sort_by_key(|s| s.name_any());
        Self {
            sets,
            cache: BTreeMap::new(),
        }
    }

    pub fn from_parts(
        mut sets: Vec<SharedSkillset>,
        cache: BTreeMap<String, BTreeMap<String, String>>,
    ) -> Self {
        sets.sort_by_key(|s| s.name_any());
        Self { sets, cache }
    }
}

fn source_view(
    s: &SharedSkillset,
    git: Option<&shared_skillset::GitSource>,
) -> Option<SharedSkillsetSourceView> {
    let git = git?;
    let status = s.status.as_ref();
    let synced = status.and_then(|st| {
        st.conditions
            .iter()
            .find(|c| c.type_ == "Synced")
            .map(|c| c.status == "True")
    });
    let message = status
        .and_then(|st| st.conditions.iter().find(|c| c.type_ == "Synced"))
        .and_then(|c| c.message.clone())
        .unwrap_or_default();
    let resolved_commit = status
        .map(|st| st.resolved_commit.clone())
        .unwrap_or_default();
    let short: String = resolved_commit.chars().take(12).collect();
    let last_synced_at = status
        .and_then(|st| st.last_synced_at.clone())
        .unwrap_or_default();
    let status_text = match synced {
        Some(true) => {
            if last_synced_at.is_empty() {
                format!("synced at {short}")
            } else {
                format!("synced at {short} · {last_synced_at}")
            }
        }
        Some(false) => {
            if message.is_empty() {
                "sync failed".into()
            } else {
                format!("sync failed: {message}")
            }
        }
        None => "not synced yet".into(),
    };
    Some(SharedSkillsetSourceView {
        url: git.url.clone(),
        git_ref: git.git_ref.clone(),
        path: git.path.clone(),
        interval: git
            .interval
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(String::from)
            .unwrap_or_else(|| api::shared_skillset::DEFAULT_GIT_INTERVAL.into()),
        auth: git.auth.is_some(),
        resolved_ref: status.map(|st| st.resolved_ref.clone()).unwrap_or_default(),
        resolved_commit,
        last_checked_at: status
            .and_then(|st| st.last_checked_at.clone())
            .unwrap_or_default(),
        last_synced_at,
        synced: synced == Some(true),
        failed: synced == Some(false),
        status: status_text,
    })
}

pub fn view(
    s: &SharedSkillset,
    cache: &BTreeMap<String, BTreeMap<String, String>>,
    groups: &[String],
) -> SharedSkillsetView {
    let name = s.name_any();
    let cached = cache.get(&name);
    let valid = shared_skillset::validate_with_cache(&name, &s.spec, cached).map(|_| ());
    let available = shared_skillset::allowed(&s.spec, groups) && valid.is_ok();
    let source = source_view(s, shared_skillset::git_source(&s.spec));
    let skills = shared_skillset::skills_of(&s.spec, cached)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, content)| SharedSkillView { name, content })
        .collect();
    SharedSkillsetView {
        name,
        description: s.spec.description.clone(),
        groups: s.spec.groups.clone(),
        skills,
        available,
        valid,
        source,
    }
}

/// Sets to show: users only the valid ones their groups allow; admins all with their status.
pub fn system_views(
    all: &SharedSkillsets,
    groups: &[String],
    admin: bool,
) -> Vec<SharedSkillsetView> {
    let mut views: Vec<_> = all
        .sets
        .iter()
        .map(|s| view(s, &all.cache, groups))
        .filter(|v| admin || v.available)
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    views
}

/// Names users in `groups` may pick in agent profiles (valid and allowed), sorted.
pub fn allowed_names(all: &SharedSkillsets, groups: &[String]) -> Vec<String> {
    let mut names: Vec<String> = system_views(all, groups, false)
        .into_iter()
        .map(|v| v.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// All `SharedSkillset` resources and Git cache ConfigMaps in the system namespace.
pub async fn all(st: &AppState) -> Result<SharedSkillsets, crate::AppError> {
    let ns = &st.0.config.system_namespace;
    let sets = Api::<SharedSkillset>::namespaced(st.0.kube.clone(), ns)
        .list(&ListParams::default())
        .await
        .map_err(crate::AppError::kube)?
        .items;
    let cache_lp = ListParams::default().labels(&format!("{}=true", shared_skillset::CACHE_LABEL));
    let cache_maps = Api::<ConfigMap>::namespaced(st.0.kube.clone(), ns)
        .list(&cache_lp)
        .await
        .map_err(crate::AppError::kube)?
        .items;
    let cache = cache_maps
        .iter()
        .filter_map(shared_skillset::parse_cache)
        .collect();
    Ok(SharedSkillsets::from_parts(sets, cache))
}

/// Find an allowed, valid set by resource name.
pub fn find_allowed<'a>(
    all: &'a SharedSkillsets,
    name: &str,
    groups: &[String],
) -> Option<&'a SharedSkillset> {
    all.sets.iter().find(|s| {
        let n = s.name_any();
        n == name
            && shared_skillset::allowed(&s.spec, groups)
            && shared_skillset::validate_with_cache(&n, &s.spec, all.cache.get(&n)).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(name: &str, yaml: &str) -> SharedSkillset {
        SharedSkillset::new(name, serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn views_filter_by_group_and_validity() {
        let all = SharedSkillsets::from_sets(vec![
            shared("open", "description: Open\nskills: {help: '# Help'}"),
            shared("dev", "groups: [dev]\nskills: {review: '# Review'}"),
            shared("broken", "skills: {'bad/name': x}"),
        ]);
        let user: Vec<_> = system_views(&all, &[], false)
            .into_iter()
            .map(|v| v.name)
            .collect();
        assert_eq!(user, ["open"]);
        let admin: Vec<_> = system_views(&all, &[], true)
            .into_iter()
            .map(|v| (v.name, v.available))
            .collect();
        assert_eq!(
            admin,
            [
                ("broken".to_string(), false),
                ("dev".to_string(), false),
                ("open".to_string(), true)
            ]
        );
        assert_eq!(allowed_names(&all, &["dev".into()]), ["dev", "open"]);
        assert!(find_allowed(&all, "dev", &["dev".into()]).is_some());
        assert!(find_allowed(&all, "dev", &[]).is_none());
    }

    #[test]
    fn git_sets_use_the_cache_and_show_sync_state() {
        let mut git = shared(
            "gitdocs",
            "description: Git docs\nsource:\n  git:\n    url: https://example/repo.git\n",
        );
        let all = SharedSkillsets::from_parts(vec![git.clone()], BTreeMap::new());
        assert!(system_views(&all, &[], false).is_empty());
        let admin = system_views(&all, &[], true);
        assert_eq!(admin.len(), 1);
        assert!(!admin[0].available);
        assert_eq!(admin[0].source.as_ref().unwrap().status, "not synced yet");

        git.status = Some(api::shared_skillset::SharedSkillsetStatus {
            observed_generation: Some(1),
            resolved_ref: "main".into(),
            resolved_commit: "0123456789abcdef".into(),
            last_checked_at: Some("2026-01-01T00:00:00Z".into()),
            last_synced_at: Some("2026-01-01T00:00:00Z".into()),
            skill_count: Some(1),
            conditions: vec![api::Condition::new("Synced", true, "Synced", "1 skill")],
        });
        let cache = BTreeMap::from([(
            "gitdocs".to_string(),
            BTreeMap::from([("guide".to_string(), "# Guide".to_string())]),
        )]);
        let all = SharedSkillsets::from_parts(vec![git], cache);
        let views = system_views(&all, &[], false);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].skills[0].name, "guide");
        assert!(
            views[0]
                .source
                .as_ref()
                .unwrap()
                .status
                .contains("synced at 0123456789ab")
        );
    }
}
