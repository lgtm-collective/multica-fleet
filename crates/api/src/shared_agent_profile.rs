//! `SharedAgentProfile`: an agent profile defined by the admins in `fleet-system` and available
//! read-only to the OIDC groups it lists (empty: everyone), like `SharedSkillset`. It holds plain
//! variables, variables taken from Secrets in `fleet-system` (`secretVars`), admin `McpServer`
//! names and `SharedSkillset` names. The controller writes the allowed profiles into the account's
//! `env-profiles` Secret as `<name>.json` (users' own profiles are written as `user-<name>.json`);
//! the portal only lists them and lets agents pick them.

use std::collections::BTreeMap;

use kube::{CustomResource, ResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Prefix under which users' own agent profiles are offered to agents and written for the
/// machine; names of shared profiles cannot start with it.
pub const USER_PREFIX: &str = "user-";
/// Most variables (plain and secret together) in one profile, as for users' own profiles.
pub const MAX_VARS: usize = 200;
/// Largest variable value, as for users' own profiles.
pub const MAX_VALUE_BYTES: usize = 16 * 1024;

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "SharedAgentProfile",
    namespaced,
    shortname = "fap",
    category = "fleet",
    printcolumn(
        name = "Description",
        type_ = "string",
        json_path = ".spec.description"
    ),
    printcolumn(name = "Groups", type_ = "string", json_path = ".spec.groups")
)]
#[serde(rename_all = "camelCase")]
pub struct SharedAgentProfileSpec {
    /// One line shown to users.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// OIDC groups whose members may use the profile; empty: every user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Environment variables, shown to users.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    /// Environment variables read from Secrets in `fleet-system`; users never see the values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_vars: BTreeMap<String, SecretVarRef>,
    /// Names of admin `McpServer`s (resolved with the user's groups).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    /// Names of `SharedSkillset`s (resolved with the user's groups).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skillsets: Vec<String>,
}

/// Secret key in `fleet-system` holding a variable's value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretVarRef {
    pub name: String,
    pub key: String,
}

/// Agent profile name (users' and shared): a short DNS label.
pub fn valid_name(n: &str) -> bool {
    (1..=30).contains(&n.len())
        && n.starts_with(|c: char| c.is_ascii_lowercase())
        && !n.ends_with('-')
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Environment variable name.
pub fn valid_var(k: &str) -> bool {
    (1..=128).contains(&k.len())
        && k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Name a user's own profile (stored as `name`) goes by in the agents map and on the machine.
pub fn user_name(name: &str) -> String {
    format!("{USER_PREFIX}{name}")
}

/// Consistency check; an invalid profile is never handed to a machine or offered to users.
pub fn validate(name: &str, s: &SharedAgentProfileSpec) -> Result<(), String> {
    if !valid_name(name) {
        return Err(
            "name: lowercase letters, digits and `-`, a letter first (at most 30 characters)"
                .into(),
        );
    }
    if name.starts_with(USER_PREFIX) {
        return Err(format!(
            "name: the prefix `{USER_PREFIX}` is reserved for users' own agent profiles"
        ));
    }
    if s.vars.len() + s.secret_vars.len() > MAX_VARS {
        return Err(format!("at most {MAX_VARS} variables per profile"));
    }
    let keys = s.vars.keys().chain(s.secret_vars.keys());
    for k in keys {
        if !valid_var(k) {
            return Err(format!("variable {k:?}: not a variable name"));
        }
        if crate::profile::reserved_env(k) {
            return Err(format!("variable {k}: set by the machine itself"));
        }
    }
    for (k, v) in &s.vars {
        if v.len() > MAX_VALUE_BYTES || v.contains('\0') {
            return Err(format!("variable {k}: value too long"));
        }
        if s.secret_vars.contains_key(k) {
            return Err(format!("variable {k}: set in both vars and secretVars"));
        }
    }
    for (k, r) in &s.secret_vars {
        if r.name.trim().is_empty() || r.key.trim().is_empty() {
            return Err(format!("secretVars.{k}: name and key are required"));
        }
    }
    for m in &s.mcp_servers {
        if m.starts_with(USER_PREFIX) {
            return Err(format!("mcpServers: {m} is a user's own server"));
        }
    }
    for set in &s.skillsets {
        if set.starts_with(USER_PREFIX) {
            return Err(format!("skillsets: {set} is a user's own skill set"));
        }
    }
    Ok(())
}

/// A user in one of `groups` may use the profile (no groups: everyone).
pub fn allowed(s: &SharedAgentProfileSpec, groups: &[String]) -> bool {
    s.groups.is_empty() || s.groups.iter().any(|g| groups.contains(g))
}

/// The valid shared profiles a user in `groups` may use, sorted by name.
pub fn allowed_profiles<'a>(
    all: &'a [SharedAgentProfile],
    groups: &[String],
) -> Vec<&'a SharedAgentProfile> {
    let mut list: Vec<_> = all
        .iter()
        .filter(|p| allowed(&p.spec, groups) && validate(&p.name_any(), &p.spec).is_ok())
        .collect();
    list.sort_by_key(|p| p.name_any());
    list
}

/// A profile as an entry of the profiles Secret (`{description, vars, mcpServers, skillsets}`,
/// MCP names not yet resolved). `secret` looks up a Secret key in `fleet-system`; a missing value
/// leaves the variable unset.
pub fn profile_doc(
    s: &SharedAgentProfileSpec,
    secret: impl Fn(&SecretVarRef) -> Option<String>,
) -> Value {
    let mut vars: serde_json::Map<String, Value> =
        s.vars.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    for (k, r) in &s.secret_vars {
        if let Some(v) = secret(r) {
            vars.insert(k.clone(), json!(v));
        }
    }
    json!({
        "description": s.description,
        "vars": vars,
        "mcpServers": s.mcp_servers,
        "skillsets": s.skillsets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(name: &str, yaml: &str) -> SharedAgentProfile {
        SharedAgentProfile::new(name, serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn validates_names_vars_and_refs() {
        let ok = shared(
            "team",
            "description: Team\ngroups: [dev]\nvars: {FOO: bar}\nsecretVars:\n  TOKEN: {name: s, key: k}\nmcpServers: [docs]\nskillsets: [review]\n",
        );
        assert_eq!(validate("team", &ok.spec), Ok(()));
        assert!(allowed(&ok.spec, &["dev".into()]));
        assert!(!allowed(&ok.spec, &["ops".into()]));
        assert!(validate("user-team", &ok.spec).is_err());
        assert!(validate("Team", &ok.spec).is_err());
        assert!(validate("a_b", &ok.spec).is_err());
        let mut bad = ok.spec.clone();
        bad.vars.insert("TOKEN".into(), "x".into());
        assert!(validate("team", &bad).is_err());
        let mut bad = ok.spec.clone();
        bad.vars.insert("1X".into(), "x".into());
        assert!(validate("team", &bad).is_err());
        let mut bad = ok.spec.clone();
        bad.vars.insert("FLEET_X".into(), "off".into());
        assert!(validate("team", &bad).is_err());
        let mut bad = ok.spec.clone();
        bad.secret_vars.insert(
            "K".into(),
            SecretVarRef {
                name: "s".into(),
                key: " ".into(),
            },
        );
        assert!(validate("team", &bad).is_err());
        let mut bad = ok.spec.clone();
        bad.mcp_servers.push("user-x".into());
        assert!(validate("team", &bad).is_err());
        let mut bad = ok.spec.clone();
        bad.skillsets.push("user-x".into());
        assert!(validate("team", &bad).is_err());
        assert_eq!(user_name("ops"), "user-ops");
    }

    #[test]
    fn allowed_profiles_and_doc_with_secrets() {
        let all = [
            shared("team", "groups: [dev]\nvars: {A: '1'}"),
            shared(
                "open",
                "secretVars: {T: {name: s, key: k}, M: {name: s, key: gone}}",
            ),
            shared("broken", "vars: {'': x}"),
        ];
        let names = |g: &[String]| {
            allowed_profiles(&all, g)
                .iter()
                .map(|p| p.name_any())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&["dev".into()]), ["open", "team"]);
        assert_eq!(names(&[]), ["open"]);
        let doc = profile_doc(&all[1].spec, |r| (r.key == "k").then(|| "secret".into()));
        assert_eq!(doc["vars"]["T"], "secret");
        assert!(doc["vars"].get("M").is_none());
        assert_eq!(doc["mcpServers"], json!([]));
    }
}
