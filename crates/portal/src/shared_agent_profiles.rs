//! Admin-defined `SharedAgentProfile` resources (system namespace), read-only for the portal, and
//! the profile names agents use: a user's own profile `<name>` goes by `user-<name>` (as the
//! controller writes it for the machine), a shared profile by its plain name.

use std::collections::BTreeMap;

use api::SharedAgentProfile;
use api::shared_agent_profile;
use kube::ResourceExt;
use kube::api::{Api, ListParams};
use serde_json::{Value, json};

use crate::AppState;

/// All `SharedAgentProfile` resources in the system namespace (sorted).
pub async fn all(st: &AppState) -> Result<Vec<SharedAgentProfile>, crate::AppError> {
    let mut items =
        Api::<SharedAgentProfile>::namespaced(st.0.kube.clone(), &st.0.config.system_namespace)
            .list(&ListParams::default())
            .await
            .map_err(crate::AppError::kube)?
            .items;
    items.sort_by_key(|s| s.name_any());
    Ok(items)
}

/// Value shown for (and compared in collision checks of) a secret variable.
pub fn secret_placeholder(r: &api::SecretVarRef) -> String {
    format!("(Secret {}/{})", r.name, r.key)
}

/// The stored profiles Secret entries as agents see them: own profiles renamed `user-<name>`,
/// every other entry (subscriptions, agents map, own MCP servers) unchanged, plus the valid shared
/// profiles the groups may use under their plain name. A shared entry carries `secretVars` (the
/// names whose values stay hidden; their values are placeholders) and `shared: true`.
pub fn for_agents(
    stored: &BTreeMap<String, Value>,
    all: &[SharedAgentProfile],
    groups: &[String],
) -> BTreeMap<String, Value> {
    for_agents_with(stored, all, groups, |r| Some(secret_placeholder(r)))
}

/// [`for_agents`] with the values of shared secret variables from `secret` (`None`: unset, as the
/// controller leaves a variable whose Secret/key is missing); the Reveal of the agent detail page
/// passes the real Secret values here.
pub fn for_agents_with(
    stored: &BTreeMap<String, Value>,
    all: &[SharedAgentProfile],
    groups: &[String],
    secret: impl Fn(&api::SecretVarRef) -> Option<String>,
) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = stored
        .iter()
        .map(|(k, v)| {
            let name = if crate::secrets::is_profile(k) {
                shared_agent_profile::user_name(k)
            } else {
                k.clone()
            };
            (name, v.clone())
        })
        .collect();
    for p in shared_agent_profile::allowed_profiles(all, groups) {
        let mut doc = shared_agent_profile::profile_doc(&p.spec, &secret);
        doc["secretVars"] = json!(p.spec.secret_vars.keys().collect::<Vec<_>>());
        doc["shared"] = json!(true);
        out.insert(p.name_any(), doc);
    }
    out
}

/// A shared agent profile as the Agent profiles page shows it (secret values never).
#[derive(Clone, Debug, PartialEq)]
pub struct SharedProfileView {
    pub name: String,
    pub description: String,
    pub groups: Vec<String>,
    pub vars: Vec<(String, String)>,
    /// `VAR` and where its value comes from (`Secret name/key`).
    pub secret_vars: Vec<(String, String)>,
    pub mcp: Vec<String>,
    pub skillsets: Vec<String>,
    /// The viewer's groups allow it and the resource is valid.
    pub available: bool,
    pub valid: Result<(), String>,
}

/// Profiles to show: users only the valid ones their groups allow; admins all with their status.
pub fn system_views(
    all: &[SharedAgentProfile],
    groups: &[String],
    admin: bool,
) -> Vec<SharedProfileView> {
    let mut views: Vec<_> = all
        .iter()
        .map(|p| {
            let name = p.name_any();
            let valid = shared_agent_profile::validate(&name, &p.spec);
            SharedProfileView {
                available: shared_agent_profile::allowed(&p.spec, groups) && valid.is_ok(),
                valid,
                description: p.spec.description.clone(),
                groups: p.spec.groups.clone(),
                vars: p.spec.vars.clone().into_iter().collect(),
                secret_vars: p
                    .spec
                    .secret_vars
                    .iter()
                    .map(|(k, r)| (k.clone(), format!("Secret {}/{}", r.name, r.key)))
                    .collect(),
                mcp: p.spec.mcp_servers.clone(),
                skillsets: p.spec.skillsets.clone(),
                name,
            }
        })
        .filter(|v| admin || v.available)
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    views
}

/// A shared profile entry of [`for_agents`].
pub fn is_shared(entry: &Value) -> bool {
    entry["shared"].as_bool().unwrap_or(false)
}

/// Variable names of a [`for_agents`] entry whose values stay hidden.
pub fn secret_vars_of(entry: &Value) -> Vec<String> {
    entry["secretVars"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_profiles_get_prefix_and_allowed_shared_profiles_are_added() {
        let all = [
            SharedAgentProfile::new(
                "team",
                serde_yaml::from_str(
                    "groups: [dev]\nvars: {A: '1'}\nsecretVars: {T: {name: s, key: k}}",
                )
                .unwrap(),
            ),
            SharedAgentProfile::new("bad", serde_yaml::from_str("vars: {FLEET_X: y}").unwrap()),
        ];
        let stored = BTreeMap::from([
            ("team".to_string(), json!({"vars": {"B": "2"}})),
            ("sub_max".to_string(), json!({"vars": {}})),
            (crate::secrets::AGENTS_ENTRY.to_string(), json!({})),
        ]);
        let view = for_agents(&stored, &all, &["dev".into()]);
        let keys: Vec<_> = view.keys().cloned().collect();
        assert_eq!(
            keys,
            [crate::secrets::AGENTS_ENTRY, "sub_max", "team", "user-team"]
        );
        assert_eq!(view["user-team"]["vars"]["B"], "2");
        assert!(is_shared(&view["team"]) && !is_shared(&view["user-team"]));
        assert_eq!(view["team"]["vars"]["T"], "(Secret s/k)");
        assert_eq!(secret_vars_of(&view["team"]), ["T"]);
        let view = for_agents(&stored, &all, &[]);
        assert!(!view.contains_key("team"));
        let names = |v: Vec<SharedProfileView>| v.into_iter().map(|v| v.name).collect::<Vec<_>>();
        assert_eq!(names(system_views(&all, &["dev".into()], false)), ["team"]);
        assert!(names(system_views(&all, &[], false)).is_empty());
        let admin = system_views(&all, &[], true);
        assert_eq!(names(admin.clone()), ["bad", "team"]);
        assert!(admin[0].valid.is_err() && !admin[1].available);
        assert_eq!(admin[1].secret_vars, [("T".into(), "Secret s/k".into())]);
    }
}
